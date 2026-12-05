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
//! - the listener waited [`IDLE_TIMEOUT`] without accepting anything of it
//!   (checked before each wait for a packet), or its owner's stream
//!   connection closed (checked when the queue is empty, so that what the
//!   connection sent before closing is dispatched first):
//!   [`HrtfUpload::expire`];
//! - the listener ends (the slot is the listener thread's, dropped with it).
//!
//! Only the owner's messages touch a transfer: a chunk or an `end` from anyone
//! else — a client whose own transfer expired or was replaced — is ignored, so
//! the end of an older transfer never disturbs a newer one. The one exception
//! is the owner itself on another link ([`Sender::continues`]): a Studio that
//! began over datagrams and moved to its stream connection mid-upload keeps
//! its transfer, on the condition that what it sends is exactly what the
//! transfer expects next.
//!
//! Known limits, which only a transfer id on the wire would lift (a contract
//! change): the other link is recognised by its address, so a second client
//! *on the owner's machine* whose stream sends exactly the expected next
//! chunk passes for the owner; a stale chunk of the owner's own replaced
//! transfer cannot be told from a bad chunk of its new one, which is then
//! dropped rather than filled with it; and a transfer does not survive its
//! owner's stream connection.
//!
//! The buffer follows what was received, not what `begin` announced: a `begin`
//! reserves nothing, and the bytes are kept in segments of [`SEGMENT_BYTES`],
//! so nothing is reallocated or copied as the file grows.

use std::time::{Duration, Instant};

use super::peer::Peer;

/// Cap on an uploaded HRTF file: 1 GiB.
pub(crate) const MAX_BYTES: usize = 1 << 30;

/// How long the listener may wait without accepting a chunk of a transfer
/// before dropping it. Three times what the Studio waits for room in its send
/// window before it gives an upload up (10 s), so a slow but live upload is
/// never cut.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The received bytes are held in buffers of this size (the last one
/// shorter), whatever the size of the chunks: at most one of them is partly
/// empty, and a sender of tiny chunks costs no more than one of large ones.
pub(crate) const SEGMENT_BYTES: usize = 1 << 20;

/// Who sends an upload control.
pub(crate) trait Sender: PartialEq + Clone {
    /// `self` may be the client that owns a transfer as `owner`, on another
    /// link: a stream connection from the address `owner` sent datagrams
    /// from. The Studio starts on datagrams and moves to the stream once it
    /// connects, possibly mid-upload. The address is all there is to go by:
    /// any stream from the owner's machine qualifies.
    fn continues(&self, owner: &Self) -> bool;
}

impl Sender for Peer {
    fn continues(&self, owner: &Self) -> bool {
        match (owner, self) {
            (Peer::Udp(datagram), Peer::Tcp(_)) => datagram.ip() == self.ip(),
            _ => false,
        }
    }
}

struct Transfer<O> {
    owner: O,
    name: String,
    total: usize,
    received: usize,
    segments: Vec<Vec<u8>>,
    chunks: u32,
    /// When `begin` or the last chunk was accepted, moved forward by the time
    /// the listener was busy since ([`HrtfUpload::listener_was_busy`]).
    last_activity: Instant,
}

impl<O> Transfer<O> {
    fn push(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let spare = self
                .segments
                .last()
                .map_or(0, |segment| segment.capacity() - segment.len());
            if spare == 0 {
                let size = SEGMENT_BYTES.min(self.total - self.received);
                self.segments.push(Vec::with_capacity(size));
                continue;
            }
            let (now, later) = data.split_at(spare.min(data.len()));
            if let Some(segment) = self.segments.last_mut() {
                segment.extend_from_slice(now);
            }
            self.received += now.len();
            data = later;
        }
    }
}

/// The upload slot. `O` identifies a sender (the engine's [`Peer`]).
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
    /// Everything announced was received: the file, in order, to write and
    /// select.
    Complete {
        name: String,
        segments: Vec<Vec<u8>>,
    },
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

impl<O: Sender> HrtfUpload<O> {
    /// Drop the open transfer if it is `sender`'s.
    fn drop_own(&mut self, sender: &O) -> bool {
        let own = self.open.as_ref().is_some_and(|up| up.owner == *sender);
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
            received: 0,
            // Nothing reserved: the buffer grows with the chunks.
            segments: Vec::new(),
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
        let Some(up) = self.open.as_mut() else {
            return Chunk::Ignored;
        };
        let expected = seq == up.chunks && data.len() <= up.total - up.received;
        if up.owner != *sender {
            // The owner on its other link, with exactly the next chunk: the
            // transfer follows it. Anything else from another peer is not
            // this transfer's business.
            if !(expected && sender.continues(&up.owner)) {
                return Chunk::Ignored;
            }
            up.owner = sender.clone();
        } else if !expected {
            self.open = None;
            return Chunk::Aborted;
        }
        up.push(data);
        up.chunks += 1;
        up.last_activity = now;
        Chunk::Accepted
    }

    pub(crate) fn end(&mut self, sender: &O, chunks: u32) -> End {
        let Some(up) = self.open.as_ref() else {
            return End::Ignored;
        };
        let whole = up.chunks == chunks && up.received == up.total;
        // The owner's `end` settles the transfer either way; its other link's
        // only when it completes it.
        if up.owner != *sender && !(whole && sender.continues(&up.owner)) {
            return End::Ignored;
        }
        let Some(up) = self.open.take() else {
            return End::Ignored;
        };
        if whole {
            End::Complete {
                name: up.name,
                segments: up.segments,
            }
        } else {
            End::Incomplete {
                received: up.received,
                total: up.total,
                chunks: up.chunks,
                expected_chunks: chunks,
            }
        }
    }

    /// The listener spent `busy` doing something else than waiting for a
    /// packet: that time does not count as the transfer's idleness. A chunk
    /// that waited in the queue behind a slow message — a recompute, a file
    /// write — is not a chunk that never came.
    pub(crate) fn listener_was_busy(&mut self, busy: Duration) {
        if let Some(up) = self.open.as_mut() {
            up.last_activity += busy;
        }
    }

    /// Drop the open transfer when the listener waited [`IDLE_TIMEOUT`]
    /// without accepting anything of it, or when `gone` says its owner is (a
    /// closed stream connection).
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
            received: up.received,
            total: up.total,
            why,
        })
    }

    /// Bytes the slot holds for the open transfer (its buffers' capacity).
    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> usize {
        self.open
            .as_ref()
            .map_or(0, |up| up.segments.iter().map(Vec::capacity).sum())
    }

    #[cfg(test)]
    pub(crate) fn received_bytes(&self) -> usize {
        self.open.as_ref().map_or(0, |up| up.received)
    }

    #[cfg(test)]
    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sender as the engine knows one: a datagram socket or a stream
    /// connection (`link`), on a machine (`host`). As for `Peer`, the host is
    /// all that relates two links.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Who {
        host: u8,
        link: u8,
        stream: bool,
    }

    impl Sender for Who {
        fn continues(&self, owner: &Self) -> bool {
            self.host == owner.host && self.stream && !owner.stream
        }
    }

    const fn who(host: u8, link: u8, stream: bool) -> Who {
        Who { host, link, stream }
    }

    /// Two clients on two machines, each with its datagram socket and its
    /// stream; and a second client on A's machine.
    const A: Who = who(1, 1, false);
    const A_STREAM: Who = who(1, 2, true);
    const B: Who = who(2, 1, false);
    const B_STREAM: Who = who(2, 2, true);
    const A_NEIGHBOUR: Who = who(1, 3, false);
    const A_NEIGHBOUR_STREAM: Who = who(1, 4, true);

    fn nobody_gone(_: &Who) -> bool {
        false
    }

    fn complete(name: &str, data: &[u8]) -> End {
        End::Complete {
            name: name.to_string(),
            segments: data.chunks(SEGMENT_BYTES).map(<[u8]>::to_vec).collect(),
        }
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
    fn open(sender: Who, total: usize, chunks: u32, now: Instant) -> HrtfUpload<Who> {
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
        assert_eq!(slot.end(&A, 2), complete("Set.SOFA", b"abcdef"));
        assert!(!slot.is_open());
    }

    /// `begin` reserves nothing, whatever it announces; what is held follows
    /// what was received, by less than a segment, and never passes the
    /// announced size.
    #[test]
    fn the_buffer_follows_the_chunks_not_the_announced_size() {
        let now = Instant::now();
        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", MAX_BYTES as i64, now);
        assert_eq!(slot.held_bytes(), 0);
        let chunk = vec![7u8; 300_000];
        for seq in 0..9 {
            assert_eq!(slot.chunk(&A, seq, &chunk, now), Chunk::Accepted);
            let received = slot.received_bytes();
            assert_eq!(received, chunk.len() * (seq as usize + 1));
            assert!(slot.held_bytes() >= received);
            assert!(slot.held_bytes() < received + SEGMENT_BYTES);
        }

        // A file smaller than a segment holds its own size at most.
        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", 2500, now);
        slot.chunk(&A, 0, &[0; 1000], now);
        assert!((1000..SEGMENT_BYTES).contains(&slot.held_bytes()));
    }

    /// Chunks of any size, cut anywhere across the segments, come back as the
    /// bytes that were sent, in order; a sender of one-byte chunks holds no
    /// more than one of large ones.
    #[test]
    fn chunks_of_any_size_reassemble_in_order() {
        let now = Instant::now();
        let total = 2 * SEGMENT_BYTES + 12_345;
        let file: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        for sizes in [
            [1usize, 700_001, 3],
            [SEGMENT_BYTES, 1, 64],
            [5, 5, 2_000_000],
        ] {
            let mut slot = HrtfUpload::default();
            slot.begin(A, "a.sofa", total as i64, now);
            let (mut offset, mut seq) = (0, 0u32);
            while offset < total {
                let end = (offset + sizes[seq as usize % 3]).min(total);
                assert_eq!(
                    slot.chunk(&A, seq, &file[offset..end], now),
                    Chunk::Accepted
                );
                offset = end;
                seq += 1;
            }
            assert!(slot.held_bytes() < total + SEGMENT_BYTES);
            let End::Complete { segments, .. } = slot.end(&A, seq) else {
                panic!("the transfer is whole");
            };
            assert!(segments.len() <= 3, "{} segments", segments.len());
            assert_eq!(segments.concat(), file);
        }
    }

    #[test]
    fn a_begin_with_a_bad_name_or_size_opens_nothing() {
        let now = Instant::now();
        let mut slot = HrtfUpload::<Who>::default();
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
        assert_eq!(slot.end(&A, 1), complete("b.sofa", b"wxyz"));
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
        assert_eq!(slot.end(&B, 2), complete("b.sofa", b"01234567"));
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

    /// Idleness is the time the listener waited for packets: what it spent
    /// busy (a recompute, a file write, with this transfer's next chunk in
    /// the queue behind it) does not count, however long.
    #[test]
    fn the_time_the_listener_was_busy_is_not_idleness() {
        let t0 = Instant::now();
        let mut slot = open(A, 12, 1, t0);
        slot.listener_was_busy(Duration::from_secs(45));
        let after = t0 + Duration::from_secs(45);
        assert_eq!(slot.expire(after, nobody_gone), None);
        // Had the chunk never come, the transfer would go one idle time
        // after the listener was free again.
        let just_before = after + IDLE_TIMEOUT - Duration::from_millis(1);
        assert_eq!(slot.expire(just_before, nobody_gone), None);
        assert!(slot.expire(after + IDLE_TIMEOUT, nobody_gone).is_some());
        // With nothing open there is nothing to credit.
        slot.listener_was_busy(Duration::from_secs(45));
        assert!(!slot.is_open());
    }

    /// The Studio begins over datagrams and moves to its stream connection
    /// once it is up, possibly mid-upload: the transfer follows it, and the
    /// stream then owns it (its closing drops the transfer).
    #[test]
    fn a_transfer_follows_its_client_from_datagrams_to_its_stream() {
        let now = Instant::now();
        let mut slot = open(A, 12, 1, now);
        assert_eq!(slot.chunk(&A_STREAM, 1, &[1; 4], now), Chunk::Accepted);
        assert_eq!(slot.chunk(&A_STREAM, 2, &[2; 4], now), Chunk::Accepted);
        // The datagram socket no longer owns it.
        assert_eq!(slot.end(&A, 3), End::Ignored);
        assert!(slot.expire(now, |owner| *owner == A_STREAM).is_some());

        // The `end` alone on the stream, every chunk having gone by datagram.
        let mut slot = open(A, 8, 2, now);
        assert!(matches!(slot.end(&A_STREAM, 2), End::Complete { .. }));
    }

    /// The other link takes a transfer over only with exactly what it expects
    /// next. Anything else from it — and anything at all from another
    /// machine's stream, or from another datagram socket of the owner's
    /// machine — is ignored and drops nothing.
    #[test]
    fn only_the_expected_next_message_moves_a_transfer_to_the_other_link() {
        let now = Instant::now();
        let mut slot = open(A, 12, 1, now);
        assert_eq!(slot.chunk(&A_STREAM, 0, &[0; 4], now), Chunk::Ignored);
        assert_eq!(slot.chunk(&A_STREAM, 1, &[0; 64], now), Chunk::Ignored);
        assert_eq!(slot.end(&A_STREAM, 1), End::Ignored);
        assert_eq!(slot.end(&A_STREAM, 0), End::Ignored);
        assert_eq!(slot.chunk(&B_STREAM, 1, &[9; 4], now), Chunk::Ignored);
        assert_eq!(slot.end(&B_STREAM, 1), End::Ignored);
        assert_eq!(slot.chunk(&A_NEIGHBOUR, 1, &[9; 4], now), Chunk::Ignored);
        assert_eq!(slot.end(&A_NEIGHBOUR, 1), End::Ignored);
        assert_eq!(slot.received_bytes(), 4);
        // Still the datagram socket's.
        assert_eq!(slot.chunk(&A, 1, &[1; 4], now), Chunk::Accepted);

        // From stream to datagrams there is no way back: the stream closing
        // is the end of its transfer.
        let mut slot = open(A_STREAM, 12, 1, now);
        assert_eq!(slot.chunk(&A, 1, &[1; 4], now), Chunk::Ignored);
        assert_eq!(slot.end(&A, 1), End::Ignored);
        assert_eq!(slot.received_bytes(), 4);
    }

    /// The known limit of going by the address: a second client on the
    /// owner's machine is ignored like any other, except when its stream
    /// sends exactly the chunk a datagram-owned transfer expects next, which
    /// passes for the owner's. Pinned here so that it changes knowingly (a
    /// transfer id on the wire would lift it).
    #[test]
    fn a_neighbour_of_the_owner_is_ignored_except_as_its_exact_continuation() {
        let now = Instant::now();
        let mut slot = open(A, 12, 1, now);
        assert_eq!(
            slot.chunk(&A_NEIGHBOUR_STREAM, 0, &[9; 4], now),
            Chunk::Ignored
        );
        assert_eq!(
            slot.chunk(&A_NEIGHBOUR_STREAM, 5, &[9; 4], now),
            Chunk::Ignored
        );
        assert_eq!(slot.end(&A_NEIGHBOUR_STREAM, 5), End::Ignored);
        assert_eq!(slot.received_bytes(), 4);
        assert_eq!(
            slot.chunk(&A_NEIGHBOUR_STREAM, 1, &[9; 4], now),
            Chunk::Accepted
        );

        // A stream-owned transfer has no such opening: nothing of a
        // neighbour reaches it.
        let mut slot = open(A_STREAM, 12, 1, now);
        assert_eq!(
            slot.chunk(&A_NEIGHBOUR_STREAM, 1, &[9; 4], now),
            Chunk::Ignored
        );
        assert_eq!(slot.chunk(&A_NEIGHBOUR, 1, &[9; 4], now), Chunk::Ignored);
        assert_eq!(slot.received_bytes(), 4);
    }
}
