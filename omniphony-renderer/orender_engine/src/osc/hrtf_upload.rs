//! The HRTF (SOFA) upload a client sends in chunks: `begin [s name, i
//! total_bytes]` → `chunk [i seq, b data]`* → `end [i chunks]`.
//!
//! One transfer at a time, held by the listener thread. Two invariants:
//!
//! **A transfer is its sender's.** It belongs to the peer whose `begin`
//! opened it — the source address and port of its datagrams, or its stream
//! connection — until it ends. Nothing any other peer sends feeds it, ends it
//! or gives it up: a chunk or an `end`, matching or not, from anyone else is
//! refused to that sender ([`Chunk::NotOwner`], [`End::NotOwner`]) and the
//! transfer is as it was. The one thing another peer can do to a transfer is
//! begin its own, which takes the slot (below).
//!
//! **A transfer that will never finish holds no memory, and is never
//! activated.** A transfer ends in exactly one of these ways, each of which
//! frees its buffer:
//!
//! - its owner's `end` matches what was received: the file is handed back to
//!   be written and selected ([`End::Complete`]);
//! - its owner's `end` does not match (a negative count never does: how a
//!   sender gives a transfer up), one of its owner's chunks is out of
//!   sequence or overruns the announced size, or its owner begins again (a
//!   valid `begin` replaces it, a refused one drops it);
//! - another peer begins a transfer: the newer one wins;
//! - the listener waited [`IDLE_TIMEOUT`] in all without accepting anything
//!   of it ([`HrtfUpload::waited`], told of every wait before the packet
//!   that ended it is dispatched);
//! - its owner's stream connection closed ([`HrtfUpload::closed`], told by
//!   the connection's reader through the listener's queue, behind the last
//!   packet it read);
//! - the listener ends (the slot is the listener thread's, dropped with it).
//!
//! # Who a sender is
//!
//! The peer exactly as the control listener sees it. Nothing on the wire
//! relates a client's datagram socket to its stream connection, or a client
//! to the one it was before it restarted, so the engine does not guess:
//!
//! - a client that moves from datagrams to its stream connection mid-upload
//!   (or reconnects, or restarts on another port) is another sender. What it
//!   sends of the transfer it began as the former one is refused, and that
//!   transfer goes when the idle time has passed, when the connection it was
//!   begun on closes, or when anyone begins another;
//! - two clients behind one address and port (a relay, a NAT that reuses a
//!   mapping) are one sender.
//!
//! Only a transfer id on the wire would lift these, which is a contract
//! change. Nor is a sender authenticated: whoever can send datagrams from
//! the owner's address and port is the owner, as for every other control,
//! and an owner that keeps sending chunks keeps its buffer.
//!
//! # Why a newer `begin` wins
//!
//! The alternative — refuse a `begin` while another peer's transfer is open —
//! lets a client that died mid-upload, or one that trickles chunks, keep
//! every other client from uploading until the idle time has passed (or for
//! ever). With the newer one winning, a dead client costs the others nothing:
//! its buffer stays until the idle time or the next `begin`, whichever comes
//! first, and its restarted self begins again at once. What it opens — one
//! client cutting another's upload short by beginning its own — is what any
//! control already does to the shared engine state: the upload ends in
//! selecting a file for everyone, and the last one to act decides.
//!
//! # Memory
//!
//! The buffer follows what was received, not what `begin` announced: a `begin`
//! reserves nothing, and the bytes are kept in segments of [`SEGMENT_BYTES`],
//! so nothing is reallocated or copied as the file grows.

use std::time::Duration;

/// Cap on an uploaded HRTF file: 1 GiB.
pub(crate) const MAX_BYTES: usize = 1 << 30;

/// How long the listener may wait, in all, without accepting a chunk of a
/// transfer before dropping it. Three times what the Studio waits for room in
/// its send window before it gives an upload up (10 s), so a slow but live
/// upload is never cut.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The received bytes are held in buffers of this size (the last one
/// shorter), whatever the size of the chunks: at most one of them is partly
/// empty, and a sender of tiny chunks costs no more than one of large ones.
pub(crate) const SEGMENT_BYTES: usize = 1 << 20;

struct Transfer<O> {
    owner: O,
    name: String,
    total: usize,
    received: usize,
    segments: Vec<Vec<u8>>,
    chunks: u32,
    /// What the listener waited for a packet, in all, since `begin` or the
    /// last chunk was accepted. Only waits count: the time it spends on a
    /// slow message, with this transfer's chunks queued behind it, does not.
    waited: Duration,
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

/// The upload slot. `O` identifies a sender (the engine's `Peer`).
pub(crate) struct HrtfUpload<O> {
    open: Option<Transfer<O>>,
    idle_timeout: Duration,
}

impl<O> Default for HrtfUpload<O> {
    fn default() -> Self {
        Self::with_idle_timeout(IDLE_TIMEOUT)
    }
}

impl<O> HrtfUpload<O> {
    pub(crate) fn with_idle_timeout(idle_timeout: Duration) -> Self {
        Self {
            open: None,
            idle_timeout,
        }
    }
}

/// The idle time of the listener's slot: [`IDLE_TIMEOUT`], which a test of
/// the listener shortens for the listeners started while it holds the
/// tests' serial lock.
pub(crate) fn listener_idle_timeout() -> Duration {
    #[cfg(test)]
    {
        let ms = TEST_IDLE_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    IDLE_TIMEOUT
}

#[cfg(test)]
pub(crate) static TEST_IDLE_TIMEOUT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The transfer a `begin` took the slot from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Replaced {
    pub(crate) name: String,
    /// It was the same sender's (else another peer's).
    pub(crate) own: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Begin {
    /// A transfer is open for `name`.
    Started {
        name: String,
        total: usize,
        replaced: Option<Replaced>,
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
    /// No transfer is open.
    NoTransfer,
    /// The open transfer is another peer's: it is untouched.
    NotOwner,
    /// The owner's chunk is out of sequence or past the announced size: the
    /// transfer is dropped.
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
    /// The owner ended a transfer that is not whole, or gave it up
    /// (`expected_chunks` is `None`): dropped.
    Incomplete {
        received: usize,
        total: usize,
        chunks: u32,
        expected_chunks: Option<u32>,
    },
    /// No transfer is open.
    NoTransfer,
    /// The open transfer is another peer's: it is untouched.
    NotOwner,
}

/// Why a transfer was dropped without its owner's doing.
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

/// The longest file name an upload may have: what a file system takes.
pub(crate) const MAX_NAME_BYTES: usize = 255;

/// The file name of an upload: the last path component, a `.sofa` of at
/// most [`MAX_NAME_BYTES`].
fn file_name(name: &str) -> Option<String> {
    let base = std::path::Path::new(name)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    (base.len() <= MAX_NAME_BYTES && base.to_ascii_lowercase().ends_with(".sofa")).then_some(base)
}

impl<O: PartialEq> HrtfUpload<O> {
    /// Drop the open transfer if it is `sender`'s.
    fn drop_own(&mut self, sender: &O) -> bool {
        let own = self.open.as_ref().is_some_and(|up| up.owner == *sender);
        if own {
            self.open = None;
        }
        own
    }

    fn drop_as(&mut self, why: Expiry) -> Option<Expired> {
        let up = self.open.take()?;
        Some(Expired {
            name: up.name,
            received: up.received,
            total: up.total,
            why,
        })
    }

    pub(crate) fn begin(&mut self, sender: O, name: &str, total: i64) -> Begin {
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
        let replaced = self.open.take().map(|up| Replaced {
            own: up.owner == sender,
            name: up.name,
        });
        self.open = Some(Transfer {
            owner: sender,
            name: name.clone(),
            total,
            received: 0,
            // Nothing reserved: the buffer grows with the chunks.
            segments: Vec::new(),
            chunks: 0,
            waited: Duration::ZERO,
        });
        Begin::Started {
            name,
            total,
            replaced,
        }
    }

    pub(crate) fn chunk(&mut self, sender: &O, seq: u32, data: &[u8]) -> Chunk {
        let Some(up) = self.open.as_mut() else {
            return Chunk::NoTransfer;
        };
        if up.owner != *sender {
            return Chunk::NotOwner;
        }
        // The count of chunks is the wire's, 32 bits: one more than it holds
        // (of empty chunks, which nothing else bounds) is out of sequence.
        if seq != up.chunks || seq == u32::MAX || data.len() > up.total - up.received {
            self.open = None;
            return Chunk::Aborted;
        }
        up.push(data);
        up.chunks += 1;
        up.waited = Duration::ZERO;
        Chunk::Accepted
    }

    /// The `end` of a transfer of `chunks` chunks; `None` gives it up (the
    /// negative count of the wire, which nothing received can match).
    pub(crate) fn end(&mut self, sender: &O, chunks: Option<u32>) -> End {
        match self.open.as_ref() {
            None => return End::NoTransfer,
            Some(up) if up.owner != *sender => return End::NotOwner,
            Some(_) => {}
        }
        let Some(up) = self.open.take() else {
            return End::NoTransfer;
        };
        if chunks == Some(up.chunks) && up.received == up.total {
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

    /// The listener waited `wait` for a packet. To be told before that packet
    /// is dispatched: a transfer the listener waited [`IDLE_TIMEOUT`] for in
    /// all, without accepting anything of it, is dropped, and what arrives
    /// for it afterwards — the packet that ended this wait included — finds
    /// none.
    pub(crate) fn waited(&mut self, wait: Duration) -> Option<Expired> {
        let up = self.open.as_mut()?;
        up.waited = up.waited.saturating_add(wait);
        if up.waited < self.idle_timeout {
            return None;
        }
        self.drop_as(Expiry::Idle)
    }

    /// `peer`'s stream connection closed, and everything it sent before has
    /// been dispatched: its transfer is dropped. Anyone else's stays.
    pub(crate) fn closed(&mut self, peer: &O) -> Option<Expired> {
        if self.open.as_ref()?.owner != *peer {
            return None;
        }
        self.drop_as(Expiry::OwnerGone)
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

    /// A sender as the engine knows one: a datagram socket (address and
    /// port) or a stream connection, and nothing that relates two of them.
    type Who = u8;

    /// Two clients; A's stream connection, which the engine cannot tell is
    /// A's; and A after it restarted on another port.
    const A: Who = 1;
    const A_STREAM: Who = 2;
    const A_RESTARTED: Who = 3;
    const B: Who = 4;

    const SHORT: Duration = Duration::from_secs(1);

    fn complete(name: &str, data: &[u8]) -> End {
        End::Complete {
            name: name.to_string(),
            segments: data.chunks(SEGMENT_BYTES).map(<[u8]>::to_vec).collect(),
        }
    }

    fn started(name: &str, total: usize, replaced: Option<(&str, bool)>) -> Begin {
        Begin::Started {
            name: name.to_string(),
            total,
            replaced: replaced.map(|(name, own)| Replaced {
                name: name.to_string(),
                own,
            }),
        }
    }

    fn expired(received: usize, total: usize, why: Expiry) -> Option<Expired> {
        Some(Expired {
            name: "a.sofa".to_string(),
            received,
            total,
            why,
        })
    }

    /// A slot with `sender`'s transfer of `a.sofa`, `total` bytes, open and
    /// `chunks` 4-byte chunks received (chunk `n` is four bytes `n`).
    fn open(sender: Who, total: usize, chunks: u32) -> HrtfUpload<Who> {
        let mut slot = HrtfUpload::default();
        assert_eq!(
            slot.begin(sender, "a.sofa", total as i64),
            started("a.sofa", total, None)
        );
        for seq in 0..chunks {
            assert_eq!(slot.chunk(&sender, seq, &[seq as u8; 4]), Chunk::Accepted);
        }
        slot
    }

    /// The owner's transfer of 8 bytes with its first chunk in is exactly as
    /// it was: its second chunk and its `end` complete it with its own bytes.
    fn assert_untouched(mut slot: HrtfUpload<Who>, owner: Who) {
        assert_eq!(slot.received_bytes(), 4);
        assert_eq!(slot.chunk(&owner, 1, &[1; 4]), Chunk::Accepted);
        assert_eq!(
            slot.end(&owner, Some(2)),
            complete("a.sofa", &[0, 0, 0, 0, 1, 1, 1, 1])
        );
    }

    // ── A whole transfer ────────────────────────────────────────────────

    #[test]
    fn a_whole_transfer_completes_with_its_bytes() {
        let mut slot = open(A, 8, 2);
        assert_eq!(
            slot.end(&A, Some(2)),
            complete("a.sofa", &[0, 0, 0, 0, 1, 1, 1, 1])
        );
        assert!(!slot.is_open());
        assert_eq!(slot.held_bytes(), 0);
    }

    #[test]
    fn the_buffer_follows_the_chunks_not_the_announced_size() {
        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", MAX_BYTES as i64);
        assert_eq!(slot.held_bytes(), 0, "a begin reserves nothing");
        slot.chunk(&A, 0, &[7; 100]);
        assert_eq!(slot.held_bytes(), SEGMENT_BYTES);
        // Tiny chunks fill the segment they are in: no buffer each.
        for seq in 1..1000 {
            assert_eq!(slot.chunk(&A, seq, &[7; 1]), Chunk::Accepted);
        }
        assert_eq!(slot.held_bytes(), SEGMENT_BYTES);

        // A small file holds no more than its size.
        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", 10);
        slot.chunk(&A, 0, &[7; 4]);
        assert_eq!(slot.held_bytes(), 10);
    }

    #[test]
    fn chunks_of_any_size_reassemble_in_order() {
        let total = 2 * SEGMENT_BYTES + 5;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let mut slot = HrtfUpload::default();
        slot.begin(A, "a.sofa", total as i64);
        // Chunks that straddle the segment boundaries.
        let mut seq = 0;
        for chunk in data.chunks(SEGMENT_BYTES - 3) {
            assert_eq!(slot.chunk(&A, seq, chunk), Chunk::Accepted);
            seq += 1;
        }
        assert_eq!(slot.held_bytes(), total);
        let End::Complete { segments, .. } = slot.end(&A, Some(seq)) else {
            panic!("the transfer is whole");
        };
        assert_eq!(segments.len(), 3);
        assert_eq!(segments.concat(), data);
    }

    #[test]
    fn a_begin_with_a_bad_name_or_size_opens_nothing() {
        let mut slot = HrtfUpload::default();
        let too_long = format!("{}.sofa", "n".repeat(MAX_NAME_BYTES - 4));
        assert_eq!(
            slot.begin(A, &too_long[1..], 8),
            started(&too_long[1..], 8, None),
            "the longest name"
        );
        slot = HrtfUpload::default();
        for name in ["", "a.txt", "..", "dir/", too_long.as_str()] {
            assert_eq!(
                slot.begin(A, name, 8),
                Begin::BadName { dropped_own: false },
                "{name:?}"
            );
        }
        for total in [0, -1, MAX_BYTES as i64 + 1, i64::MAX] {
            assert_eq!(
                slot.begin(A, "a.sofa", total),
                Begin::BadSize { dropped_own: false },
                "{total}"
            );
        }
        assert!(!slot.is_open());
        // A path is reduced to its file name.
        assert_eq!(
            slot.begin(A, "../../etc/a.SOFA", 8),
            started("a.SOFA", 8, None)
        );
    }

    // ── A transfer is its sender's ──────────────────────────────────────

    /// The reviewer's case on #916: B's transfer is open, A gives its own
    /// (long gone) transfer up. B's is not A's to end.
    #[test]
    fn an_end_from_another_peer_does_not_end_a_transfer() {
        for end in [None, Some(0), Some(1), Some(2), Some(u32::MAX)] {
            let mut slot = open(B, 8, 1);
            assert_eq!(slot.end(&A, end), End::NotOwner, "{end:?}");
            assert_untouched(slot, B);
        }
    }

    /// Not even the `end` that would complete it.
    #[test]
    fn a_matching_end_from_another_peer_does_not_complete_a_transfer() {
        let mut slot = open(B, 8, 2);
        assert_eq!(slot.end(&A, Some(2)), End::NotOwner);
        assert_eq!(slot.received_bytes(), 8);
        assert_eq!(
            slot.end(&B, Some(2)),
            complete("a.sofa", &[0, 0, 0, 0, 1, 1, 1, 1])
        );
    }

    /// Another peer's chunk neither feeds a transfer (the one it expects
    /// next) nor aborts it (any other).
    #[test]
    fn a_chunk_from_another_peer_neither_feeds_nor_aborts_a_transfer() {
        for (seq, data) in [
            (1, &[9u8; 4][..]),
            (0, &[9; 4]),
            (7, &[9; 4]),
            (1, &[9; 64]),
            (1, &[]),
        ] {
            let mut slot = open(B, 8, 1);
            assert_eq!(slot.chunk(&A, seq, data), Chunk::NotOwner, "{seq}");
            assert_untouched(slot, B);
        }
    }

    /// Another peer's refused `begin` drops nothing of the owner's.
    #[test]
    fn a_refused_begin_drops_only_its_senders_transfer() {
        let mut slot = open(B, 8, 1);
        assert_eq!(
            slot.begin(A, "a.txt", 8),
            Begin::BadName { dropped_own: false }
        );
        assert_eq!(
            slot.begin(A, "a.sofa", 0),
            Begin::BadSize { dropped_own: false }
        );
        assert_untouched(slot, B);

        let mut slot = open(A, 8, 1);
        assert_eq!(
            slot.begin(A, "a.txt", 8),
            Begin::BadName { dropped_own: true }
        );
        assert!(!slot.is_open());
        let mut slot = open(A, 8, 1);
        assert_eq!(
            slot.begin(A, "a.sofa", -3),
            Begin::BadSize { dropped_own: true }
        );
        assert!(!slot.is_open());
    }

    /// The engine does not guess that two senders are one client: the same
    /// client on its stream connection, or back on another port, is refused
    /// like anyone else — what it sends is exactly what the transfer expects
    /// next, which a stranger's could be too.
    #[test]
    fn the_owner_on_another_link_or_port_is_another_sender() {
        for other in [A_STREAM, A_RESTARTED] {
            let mut slot = open(A, 8, 1);
            assert_eq!(slot.chunk(&other, 1, &[1; 4]), Chunk::NotOwner);
            assert_eq!(slot.end(&other, None), End::NotOwner);
            assert_eq!(slot.end(&other, Some(1)), End::NotOwner);
            assert_untouched(slot, A);
        }
    }

    /// Nor the other way round: a transfer begun on a stream connection is
    /// not the datagram socket's.
    #[test]
    fn a_stream_transfer_is_not_its_clients_datagram_sockets() {
        let mut slot = open(A_STREAM, 8, 1);
        assert_eq!(slot.chunk(&A, 1, &[1; 4]), Chunk::NotOwner);
        assert_eq!(slot.end(&A, None), End::NotOwner);
        assert_untouched(slot, A_STREAM);
    }

    // ── A newer begin wins ──────────────────────────────────────────────

    #[test]
    fn a_second_begin_from_the_owner_replaces_its_transfer() {
        let mut slot = open(A, 8, 1);
        assert_eq!(
            slot.begin(A, "b.sofa", 4),
            started("b.sofa", 4, Some(("a.sofa", true)))
        );
        assert_eq!(slot.held_bytes(), 0, "the first transfer's bytes are gone");
        assert_eq!(slot.chunk(&A, 0, &[5; 4]), Chunk::Accepted);
        assert_eq!(slot.end(&A, Some(1)), complete("b.sofa", &[5; 4]));
    }

    /// Another peer's `begin` takes the slot, and from then on the former
    /// owner is anyone else: what is left of its transfer — chunks in
    /// flight, its `end`, its giving up — does not reach the newer one.
    #[test]
    fn a_begin_from_another_peer_takes_the_slot_and_keeps_it() {
        let mut slot = open(A, 12, 1);
        assert_eq!(
            slot.begin(B, "b.sofa", 8),
            started("b.sofa", 8, Some(("a.sofa", false)))
        );
        assert_eq!(slot.held_bytes(), 0, "A's bytes are gone");
        assert_eq!(slot.chunk(&B, 0, &[5; 4]), Chunk::Accepted);

        assert_eq!(slot.chunk(&A, 1, &[1; 4]), Chunk::NotOwner);
        assert_eq!(slot.chunk(&A, 2, &[2; 4]), Chunk::NotOwner);
        assert_eq!(slot.end(&A, Some(3)), End::NotOwner);
        assert_eq!(slot.end(&A, None), End::NotOwner);

        assert_eq!(slot.chunk(&B, 1, &[6; 4]), Chunk::Accepted);
        assert_eq!(
            slot.end(&B, Some(2)),
            complete("b.sofa", &[5, 5, 5, 5, 6, 6, 6, 6])
        );
    }

    /// A client that died mid-upload costs the others nothing: no wait for
    /// its transfer to expire. Its restarted self begins again at once too.
    #[test]
    fn a_dead_clients_transfer_does_not_hold_the_slot() {
        for next in [B, A_RESTARTED] {
            let mut slot = open(A, 1 << 20, 3);
            assert_eq!(
                slot.begin(next, "b.sofa", 4),
                started("b.sofa", 4, Some(("a.sofa", false)))
            );
            assert_eq!(slot.chunk(&next, 0, &[5; 4]), Chunk::Accepted);
            assert_eq!(slot.end(&next, Some(1)), complete("b.sofa", &[5; 4]));
        }
    }

    // ── A transfer that will never finish ───────────────────────────────

    #[test]
    fn a_transfer_abandoned_after_begin_expires() {
        let mut slot = open(A, 8, 0);
        assert_eq!(slot.waited(IDLE_TIMEOUT - SHORT), None);
        assert!(slot.is_open());
        assert_eq!(slot.waited(SHORT), expired(0, 8, Expiry::Idle));
        assert!(!slot.is_open());
        assert_eq!(slot.waited(IDLE_TIMEOUT), None, "nothing left to expire");
    }

    #[test]
    fn a_transfer_abandoned_after_some_chunks_expires() {
        let mut slot = open(A, 1 << 20, 3);
        assert_eq!(slot.held_bytes(), 1 << 20);
        assert_eq!(
            slot.waited(IDLE_TIMEOUT),
            expired(12, 1 << 20, Expiry::Idle)
        );
        assert_eq!(slot.held_bytes(), 0);
    }

    /// Every byte arrived, the `end` never did: not activated, and dropped.
    #[test]
    fn a_whole_transfer_without_its_end_expires() {
        let mut slot = open(A, 8, 2);
        assert_eq!(slot.waited(IDLE_TIMEOUT), expired(8, 8, Expiry::Idle));
        assert_eq!(slot.end(&A, Some(2)), End::NoTransfer);
    }

    /// The waits add up across packets that are not the transfer's — other
    /// clients' traffic does not keep it alive — and start again at each
    /// accepted chunk.
    #[test]
    fn the_waits_add_up_until_a_chunk_is_accepted() {
        let mut slot = open(A, 12, 1);
        for _ in 0..29 {
            assert_eq!(slot.waited(SHORT), None);
            // Refused traffic is not activity.
            assert_eq!(slot.chunk(&B, 1, &[9; 4]), Chunk::NotOwner);
            assert_eq!(slot.end(&B, None), End::NotOwner);
        }
        assert_eq!(slot.chunk(&A, 1, &[1; 4]), Chunk::Accepted);
        for _ in 0..29 {
            assert_eq!(slot.waited(SHORT), None);
        }
        assert_eq!(slot.waited(SHORT), expired(8, 12, Expiry::Idle));
    }

    /// The wait is counted before the packet that ended it is dispatched: a
    /// chunk or an `end` that comes after the idle time finds no transfer,
    /// however whole it would have made it.
    #[test]
    fn what_arrives_after_the_idle_time_finds_no_transfer() {
        let mut slot = open(A, 8, 1);
        assert_eq!(slot.waited(IDLE_TIMEOUT), expired(4, 8, Expiry::Idle));
        assert_eq!(slot.chunk(&A, 1, &[1; 4]), Chunk::NoTransfer);
        assert_eq!(slot.end(&A, Some(2)), End::NoTransfer);
        assert_eq!(slot.end(&A, None), End::NoTransfer);
        assert_eq!(slot.held_bytes(), 0);

        let mut slot = open(A, 8, 2);
        assert_eq!(slot.waited(IDLE_TIMEOUT - SHORT), None);
        assert!(slot.waited(SHORT).is_some());
        assert_eq!(slot.end(&A, Some(2)), End::NoTransfer);
    }

    /// The chunk count is 32 bits: a sender of empty chunks does not wrap
    /// it round, its transfer is dropped at the last one it can count.
    #[test]
    fn a_transfer_cannot_outgrow_its_chunk_count() {
        let mut slot = open(A, 8, 0);
        slot.open.as_mut().unwrap().chunks = u32::MAX - 1;
        assert_eq!(slot.chunk(&A, u32::MAX - 1, &[]), Chunk::Accepted);
        assert_eq!(slot.chunk(&A, u32::MAX, &[]), Chunk::Aborted);
        assert!(!slot.is_open());
    }

    /// A wait too long to add does not wrap round to a short one.
    #[test]
    fn an_endless_wait_expires_a_transfer() {
        let mut slot = open(A, 8, 1);
        assert_eq!(slot.waited(SHORT), None);
        assert_eq!(slot.waited(Duration::MAX), expired(4, 8, Expiry::Idle));
    }

    #[test]
    fn a_transfer_whose_owners_connection_closed_is_dropped_at_once() {
        let mut slot = open(A_STREAM, 8, 1);
        assert_eq!(slot.closed(&A_STREAM), expired(4, 8, Expiry::OwnerGone));
        assert_eq!(slot.held_bytes(), 0);
        assert_eq!(slot.closed(&A_STREAM), None);
    }

    /// A connection that closes takes its own transfer only: not the one
    /// that replaced it, nor anyone else's.
    #[test]
    fn a_closed_connection_does_not_drop_another_peers_transfer() {
        let mut slot = open(B, 8, 1);
        assert_eq!(slot.closed(&A_STREAM), None);
        assert_untouched(slot, B);

        let mut slot = open(A_STREAM, 8, 1);
        slot.begin(B, "a.sofa", 8);
        slot.chunk(&B, 0, &[0; 4]);
        assert_eq!(slot.closed(&A_STREAM), None);
        assert_untouched(slot, B);
    }

    #[test]
    fn a_mismatched_end_drops_the_transfer() {
        // Too few bytes, a wrong count, giving up — even a whole transfer.
        for (chunks, end) in [
            (1, Some(1)),
            (1, Some(2)),
            (2, Some(1)),
            (2, Some(3)),
            (1, None),
            (2, None),
        ] {
            let mut slot = open(A, 8, chunks);
            assert_eq!(
                slot.end(&A, end),
                End::Incomplete {
                    received: 4 * chunks as usize,
                    total: 8,
                    chunks,
                    expected_chunks: end,
                }
            );
            assert!(!slot.is_open());
            assert_eq!(slot.held_bytes(), 0);
        }
    }

    #[test]
    fn an_out_of_sequence_or_oversize_chunk_drops_the_transfer() {
        for (seq, len) in [(0, 4), (2, 4), (1, 5)] {
            let mut slot = open(A, 8, 1);
            assert_eq!(slot.chunk(&A, seq, &vec![0; len]), Chunk::Aborted);
            assert!(!slot.is_open());
            assert_eq!(slot.held_bytes(), 0);
            // The rest of it finds nothing, and activates nothing.
            assert_eq!(slot.chunk(&A, 1, &[1; 4]), Chunk::NoTransfer);
            assert_eq!(slot.end(&A, Some(2)), End::NoTransfer);
        }
    }

    /// The expiry of an older transfer is the older transfer's: a newer one
    /// starts its own count.
    #[test]
    fn a_newer_transfer_does_not_inherit_the_wait_of_the_one_it_replaced() {
        let mut slot = open(A, 8, 1);
        assert_eq!(slot.waited(IDLE_TIMEOUT - SHORT), None);
        slot.begin(B, "a.sofa", 8);
        assert_eq!(slot.waited(IDLE_TIMEOUT - SHORT), None);
        assert_eq!(slot.chunk(&B, 0, &[0; 4]), Chunk::Accepted);
        assert_untouched(slot, B);
    }
}
