//! The speaker gain tables the renderer sends in chunks: their reassembly, the
//! requests for the chunks that are missing, and the decoding of both formats.

use std::time::{Duration, Instant};

use rosc::OscType;

// ── speaker gain table reassembly (chunked, compressed artifact over OSC) ──────
// Chunks arrive as `[version u32 LE][chunk_index u32 LE][artifact bytes]`. We
// reassemble per version, then inflate + decode the evaluation-artifact byte
// format (mirror of renderer's evaluation_artifact: MAGIC "OEVL" + version +
// metadata_len + payload_len + metadata JSON + zlib payload of f32 positions and
// gains) into one [`GainTable`]. The model holds the transfers
// (`Live::gain_table_transfers`): events feed them, and the listener asks for
// what they miss.
/// One in-flight chunked transfer.
struct GainTableAsm {
    chunk_count: usize,
    /// Bytes received so far, bounded by [`GAINTABLE_MAX_BYTES`].
    received: usize,
    chunks: std::collections::BTreeMap<u32, Vec<u8>>,
    /// Last time a chunk (or the meta) arrived; drives the stall → NACK timer.
    last_activity: Option<Instant>,
    nack_rounds: u8,
    /// Arrival order, used to evict the oldest when over capacity.
    started: Instant,
}

/// In-flight transfers, keyed by payload version.
///
/// They are not tied to one renderer: a reconnection keeps them, and what they
/// miss is asked of whichever renderer answers.
///
/// A **map**, not a single slot: the renderer pushes one field per subscribed
/// target, and rapid topology changes queue several transfers back to back. A
/// single slot meant an arriving transfer wiped the one still streaming, whose
/// remaining chunks were then dropped as foreign — the client never completed
/// it and never asked again, so a display could sit on a stale field
/// indefinitely. Keyed by version, concurrent transfers simply coexist.
#[derive(Default)]
pub(crate) struct GainTableTransfers(std::collections::BTreeMap<u32, GainTableAsm>);

/// Most transfers reassembled at once. Beyond this the oldest is dropped: it is
/// either finished or hopeless, and an unbounded map is a memory leak on a
/// client that keeps missing chunks.
const GAINTABLE_MAX_INFLIGHT: usize = 6;

/// Largest gain-table artifact accepted, compressed as received and inflated
/// as decoded: the engine's own evaluation-table budget. The transfer arrives
/// on a port open to the network, so its sizes — the meta's chunk count, the
/// chunks themselves, the inflated payload, the dimensions in its metadata —
/// are all bounded before anything is allocated from them.
const GAINTABLE_MAX_BYTES: usize = 256 << 20;
/// Most chunks a transfer may announce: the budget in the engine's 1 KiB
/// chunks. A larger count would have the NACK list every index up to it.
const GAINTABLE_MAX_CHUNKS: usize = GAINTABLE_MAX_BYTES / 1024;

// Reliability for the chunked UDP transfer: if the burst stalls (lost datagrams),
// re-request just the missing chunk indices. The receive buffer already absorbs the
// burst itself; this recovers real network loss for the remote (Studio ≠ renderer
// host) case. The renderer's `/nack` handler resends from a deterministic rebuild.
const GAINTABLE_NACK_TIMEOUT: Duration = Duration::from_millis(120);
const GAINTABLE_MAX_NACK_ROUNDS: u8 = 12;
// Cap indices per NACK datagram to stay under a typical MTU.
const GAINTABLE_NACK_MAX_INDICES: usize = 256;

impl GainTableTransfers {
    /// Whether none is in flight, and so nothing can be missing.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn on_meta(&mut self, json: &str) {
        let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
        let version = v.get("version").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        let chunk_count = v.get("chunk_count").and_then(|x| x.as_u64()).unwrap_or(0);
        if chunk_count == 0 || chunk_count > GAINTABLE_MAX_CHUNKS as u64 {
            if chunk_count != 0 {
                log::warn!("[osc] gaintable: refusing a transfer of {chunk_count} chunks");
            }
            return;
        }
        let chunk_count = chunk_count as usize;
        let now = Instant::now();
        let map = &mut self.0;
        // A repeated meta for a version already in flight restarts *that*
        // transfer only, leaving the others untouched.
        map.insert(
            version,
            GainTableAsm {
                chunk_count,
                received: 0,
                chunks: std::collections::BTreeMap::new(),
                last_activity: Some(now),
                nack_rounds: 0,
                started: now,
            },
        );
        while map.len() > GAINTABLE_MAX_INFLIGHT {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, asm)| asm.started)
                .map(|(version, _)| *version)
            {
                log::warn!("[osc] gaintable: dropping oldest in-flight transfer {oldest}");
                map.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// Take one chunk: the table, once it was the last one missing.
    pub(crate) fn on_chunk(&mut self, bytes: &[u8]) -> Option<GainTable> {
        if bytes.len() < 8 {
            return None;
        }
        let version = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
        let index = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let artifact = {
            let map = &mut self.0;
            // Route the chunk to ITS transfer: another one being in flight is no
            // longer a reason to drop it.
            let asm = map.get_mut(&version)?;
            // An index the meta did not announce is not part of the transfer.
            if index as usize >= asm.chunk_count {
                return None;
            }
            let payload = &bytes[8..];
            let previous = asm.chunks.get(&index).map_or(0, Vec::len);
            asm.received = asm.received - previous + payload.len();
            if asm.received > GAINTABLE_MAX_BYTES {
                log::warn!("[osc] gaintable transfer {version} exceeds its budget; dropped");
                map.remove(&version);
                return None;
            }
            asm.chunks.insert(index, payload.to_vec());
            asm.last_activity = Some(Instant::now());
            if asm.chunks.len() != asm.chunk_count {
                return None;
            }
            let mut artifact = Vec::new();
            for c in asm.chunks.values() {
                artifact.extend_from_slice(c);
            }
            map.remove(&version);
            artifact
        };
        decode_evaluation_artifact(&artifact, version)
    }

    /// Every stalled transfer's `(version, missing_indices)` to re-request (arming
    /// their next round); a transfer is abandoned after `GAINTABLE_MAX_NACK_ROUNDS`.
    ///
    /// All of them, not just one: with several transfers in flight, recovering only
    /// the first would leave the others to rot — the silent-staleness failure this
    /// map exists to prevent.
    pub(crate) fn check_nack(&mut self, now: Instant) -> Vec<(u32, Vec<u32>)> {
        let mut out = Vec::new();
        let mut abandoned = Vec::new();
        for (version, asm) in self.0.iter_mut() {
            let Some(last) = asm.last_activity else {
                continue;
            };
            if now.duration_since(last) < GAINTABLE_NACK_TIMEOUT {
                continue;
            }
            if asm.nack_rounds >= GAINTABLE_MAX_NACK_ROUNDS {
                log::warn!(
                    "[osc] gaintable transfer {version} abandoned: {}/{} chunks after {} NACK rounds",
                    asm.chunks.len(),
                    asm.chunk_count,
                    asm.nack_rounds
                );
                abandoned.push(*version);
                continue;
            }
            let missing: Vec<u32> = (0..asm.chunk_count as u32)
                .filter(|i| !asm.chunks.contains_key(i))
                .collect();
            if missing.is_empty() {
                continue;
            }
            asm.nack_rounds += 1;
            asm.last_activity = Some(now);
            out.push((*version, missing));
        }
        for version in abandoned {
            self.0.remove(&version);
        }
        out
    }
}

/// The NACK messages asking the renderer again for gain-table `version`'s
/// `missing` chunks, a bounded number of indices each. The listener sends
/// them on its link to the renderer.
pub(crate) fn gaintable_nack_messages(version: u32, missing: &[u32]) -> Vec<Vec<OscType>> {
    missing
        .chunks(GAINTABLE_NACK_MAX_INDICES)
        .map(|group| {
            let mut args = Vec::with_capacity(group.len() + 1);
            args.push(OscType::Int(version as i32));
            args.extend(group.iter().map(|&i| OscType::Int(i as i32)));
            args
        })
        .collect()
}

/// One crossover band of a band-aware gain table.
#[derive(Debug, Clone)]
pub struct BandEdge {
    pub low_hz: f64,
    pub high_hz: Option<f64>,
}

/// A decoded gain-table artifact. The host hands these to the webview as JSON
/// (`speaker_gaintable` event); here they stay typed.
#[derive(Debug, Clone)]
pub enum GainTable {
    /// "OBGT": one speaker's band-aware cartesian table (or the all-speaker
    /// energy field when `speaker_index == -1`). `data` is the inflated f32
    /// payload: grid positions first, then per-band gains, in the order the
    /// webview's `Float32Array` views slice it.
    CartesianBands {
        version: u32,
        speaker_index: i64,
        x_count: usize,
        y_count: usize,
        z_count: usize,
        band_count: usize,
        bands: Vec<BandEdge>,
        data: Vec<f32>,
    },
    /// "OEVL" cartesian domain: per-speaker gains over an x/y/z grid.
    Cartesian {
        version: u32,
        speaker_count: usize,
        x_positions: Vec<f32>,
        y_positions: Vec<f32>,
        z_positions: Vec<f32>,
        /// `x_count * y_count * z_count * speaker_count`.
        gains: Vec<f32>,
    },
    /// "OEVL" polar domain.
    Polar {
        version: u32,
        speaker_count: usize,
        azimuth_positions: Vec<f32>,
        elevation_positions: Vec<f32>,
        distance_positions: Vec<f32>,
        gains: Vec<f32>,
    },
}

impl GainTable {
    /// Speaker index this table describes; whole-layout tables report `-1`.
    pub fn speaker_index(&self) -> i64 {
        match self {
            GainTable::CartesianBands { speaker_index, .. } => *speaker_index,
            GainTable::Cartesian { .. } | GainTable::Polar { .. } => -1,
        }
    }

    pub fn version(&self) -> u32 {
        match self {
            GainTable::CartesianBands { version, .. }
            | GainTable::Cartesian { version, .. }
            | GainTable::Polar { version, .. } => *version,
        }
    }
}

fn inflate(bytes: &[u8]) -> Option<Vec<u8>> {
    inflate_at_most(bytes, GAINTABLE_MAX_BYTES)
}

/// Inflate `bytes`, refusing a payload that inflates past `limit`: a few
/// kilobytes of zlib can stand for gigabytes.
fn inflate_at_most(bytes: &[u8], limit: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(bytes)
        .take(limit as u64 + 1)
        .read_to_end(&mut raw)
        .ok()?;
    (raw.len() <= limit).then_some(raw)
}

fn f32_le(raw: &[u8]) -> Vec<f32> {
    raw.chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect()
}

/// Decode the band-aware gain table ("OBGT") for one speaker.
fn decode_band_gaintable(bytes: &[u8], version: u32) -> Option<GainTable> {
    if bytes.len() < 16 || &bytes[0..4] != b"OBGT" {
        return None;
    }
    let (metadata, raw) = artifact_parts(bytes)?;

    let dim = |k: &str| metadata.get(k).and_then(|x| x.as_u64()).map(|x| x as usize);
    let x_count = dim("x_count")?;
    let y_count = dim("y_count")?;
    let z_count = dim("z_count")?;
    let band_count = dim("band_count")?;
    // The grid positions, then one gain per cell and band: the dimensions
    // come from the network, so the payload must hold what they announce,
    // with no product overflowing on the way.
    if [x_count, y_count, z_count, band_count].contains(&0) {
        return None;
    }
    let positions = x_count.checked_add(y_count)?.checked_add(z_count)?;
    let floats = cells(&[x_count, y_count, z_count, band_count])?.checked_add(positions)?;
    if raw.len() / 4 < floats {
        return None;
    }
    // Signed: -1 (GLOBAL_ENERGY_INDEX) marks the all-speaker energy field, and
    // an unsigned read would silently fold it onto speaker 0.
    let speaker_index = metadata
        .get("speaker_index")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let bands = metadata
        .get("bands")
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .map(|b| BandEdge {
                    low_hz: b.get("low_hz").and_then(|x| x.as_f64()).unwrap_or(0.0),
                    high_hz: b.get("high_hz").and_then(|x| x.as_f64()),
                })
                .collect()
        })
        .unwrap_or_default();

    Some(GainTable::CartesianBands {
        version,
        speaker_index,
        x_count,
        y_count,
        z_count,
        band_count,
        bands,
        data: f32_le(&raw),
    })
}

/// An artifact's JSON metadata and inflated payload, from its 16-byte header
/// (magic, version, metadata length, payload length). The lengths come from
/// the network: checked, not trusted.
fn artifact_parts(bytes: &[u8]) -> Option<(serde_json::Value, Vec<u8>)> {
    let len_at = |at: usize| -> Option<usize> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize)
    };
    let meta_end = 16usize.checked_add(len_at(8)?)?;
    let payload_end = meta_end.checked_add(len_at(12)?)?;
    let metadata = serde_json::from_slice(bytes.get(16..meta_end)?).ok()?;
    let raw = inflate(bytes.get(meta_end..payload_end)?)?;
    Some((metadata, raw))
}

/// The product of a table's dimensions, `None` when it overflows.
fn cells(dims: &[usize]) -> Option<usize> {
    dims.iter().try_fold(1usize, |acc, &d| acc.checked_mul(d))
}

fn decode_evaluation_artifact(bytes: &[u8], version: u32) -> Option<GainTable> {
    if bytes.len() < 16 {
        return None;
    }
    if &bytes[0..4] == b"OBGT" {
        return decode_band_gaintable(bytes, version);
    }
    if &bytes[0..4] != b"OEVL" {
        return None;
    }
    let (metadata, raw) = artifact_parts(bytes)?;

    let domain = metadata.get("domain")?;
    let kind = domain.get("kind")?.as_str()?;
    let dim = |k: &str| domain.get(k).and_then(|x| x.as_u64()).map(|x| x as usize);
    let mut off = 0usize;
    let mut read_f32 = |count: usize| -> Option<Vec<f32>> {
        let end = count.checked_mul(4).and_then(|n| n.checked_add(off))?;
        if end > raw.len() {
            return None;
        }
        let v = f32_le(&raw[off..end]);
        off = end;
        Some(v)
    };

    match kind {
        "cartesian" => {
            let (xc, yc, zc, sc) = (
                dim("x_count")?,
                dim("y_count")?,
                dim("z_count")?,
                dim("speaker_count")?,
            );
            let x_positions = read_f32(xc)?;
            let y_positions = read_f32(yc)?;
            let z_positions = read_f32(zc)?;
            let gains = read_f32(cells(&[xc, yc, zc, sc])?)?;
            Some(GainTable::Cartesian {
                version,
                speaker_count: sc,
                x_positions,
                y_positions,
                z_positions,
                gains,
            })
        }
        "polar" => {
            let (ac, ec, dc, sc) = (
                dim("azimuth_count")?,
                dim("elevation_count")?,
                dim("distance_count")?,
                dim("speaker_count")?,
            );
            let azimuth_positions = read_f32(ac)?;
            let elevation_positions = read_f32(ec)?;
            let distance_positions = read_f32(dc)?;
            let gains = read_f32(cells(&[ac, ec, dc, sc])?)?;
            Some(GainTable::Polar {
                version,
                speaker_count: sc,
                azimuth_positions,
                elevation_positions,
                distance_positions,
                gains,
            })
        }
        _ => None,
    }
}

/// The gain-table transfer arrives on a port open to the network: whatever it
/// says, it is decoded within bounds or refused — never a panic, never an
/// allocation sized by a number it carries.
#[cfg(test)]
mod gaintable_untrusted_tests {
    use super::*;
    use std::io::Write as _;

    fn zlib(raw: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(raw).unwrap();
        e.finish().unwrap()
    }

    /// An artifact: magic, version, metadata length, payload length, then
    /// the metadata JSON and the zlib payload.
    pub(super) fn artifact(magic: &[u8; 4], metadata: &serde_json::Value, raw: &[u8]) -> Vec<u8> {
        let meta = serde_json::to_vec(metadata).unwrap();
        let payload = zlib(raw);
        let mut out = magic.to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&meta);
        out.extend_from_slice(&payload);
        out
    }

    pub(super) fn floats(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    pub(super) fn cartesian(x: u64, y: u64, z: u64, speakers: u64) -> serde_json::Value {
        serde_json::json!({ "domain": {
            "kind": "cartesian", "x_count": x, "y_count": y, "z_count": z,
            "speaker_count": speakers
        }})
    }

    #[test]
    fn a_well_formed_cartesian_table_decodes() {
        // 2 x 1 x 1 cells, 2 speakers: 2 + 1 + 1 positions, 4 gains.
        let raw = floats(&[-1.0, 1.0, 0.0, 0.0, 0.1, 0.2, 0.3, 0.4]);
        let table = decode_evaluation_artifact(&artifact(b"OEVL", &cartesian(2, 1, 1, 2), &raw), 9)
            .expect("decodes");
        match table {
            GainTable::Cartesian {
                version,
                speaker_count,
                x_positions,
                gains,
                ..
            } => {
                assert_eq!((version, speaker_count), (9, 2));
                assert_eq!(x_positions, vec![-1.0, 1.0]);
                assert_eq!(gains, vec![0.1, 0.2, 0.3, 0.4]);
            }
            other => panic!("expected a cartesian table, got {other:?}"),
        }
    }

    fn bands(x: u64, y: u64, z: u64, bands: u64) -> serde_json::Value {
        serde_json::json!({
            "x_count": x, "y_count": y, "z_count": z, "band_count": bands,
            "speaker_index": 3
        })
    }

    /// The band-aware table's dimensions are checked against its payload,
    /// like the evaluation table's: its consumer slices by them.
    #[test]
    fn a_band_table_holds_what_its_dimensions_announce() {
        // 2 x 1 x 1 cells, 2 bands: 2 + 1 + 1 positions, 4 gains.
        let raw = floats(&[-1.0, 1.0, 0.0, 0.0, 0.1, 0.2, 0.3, 0.4]);
        match decode_evaluation_artifact(&artifact(b"OBGT", &bands(2, 1, 1, 2), &raw), 4) {
            Some(GainTable::CartesianBands {
                speaker_index,
                band_count,
                data,
                ..
            }) => {
                assert_eq!((speaker_index, band_count), (3, 2));
                assert_eq!(data.len(), 8);
            }
            other => panic!("expected a band table, got {other:?}"),
        }

        let huge = u64::MAX / 2;
        let four = floats(&[0.0; 4]);
        for (metadata, raw) in [
            // One cell, four floats: an absurd band count overflows its
            // product with the cells (the review's probe).
            (bands(1, 1, 1, u64::MAX), &four),
            (bands(1, 1, 1, huge), &four),
            (bands(huge, huge, huge, 1), &four),
            (bands(1 << 40, 1 << 40, 1, 1), &four),
            // Sound arithmetic, a payload too short for it.
            (bands(2, 1, 1, 3), &raw),
            (bands(0, 1, 1, 1), &raw),
            (bands(1, 1, 1, 0), &raw),
        ] {
            assert!(
                decode_evaluation_artifact(&artifact(b"OBGT", &metadata, raw), 1).is_none(),
                "{metadata}"
            );
        }
    }

    #[test]
    fn dimensions_lengths_and_magic_from_the_network_are_checked() {
        let raw = floats(&[0.0; 8]);
        let huge = u64::MAX / 2;
        for metadata in [
            cartesian(huge, huge, huge, huge),
            cartesian(1 << 40, 1 << 40, 1, 1),
            cartesian(1_000_000, 1, 1, 1),
            // Small axes, so the positions read; the gain count overflows.
            cartesian(2, 1, 1, huge),
            cartesian(2, 2, 2, u64::MAX / 4),
            serde_json::json!({ "domain": { "kind": "polar", "azimuth_count": huge,
                "elevation_count": huge, "distance_count": 2, "speaker_count": 2 } }),
            serde_json::json!({ "domain": { "kind": "hexagonal" } }),
            serde_json::json!({}),
        ] {
            assert!(
                decode_evaluation_artifact(&artifact(b"OEVL", &metadata, &raw), 1).is_none(),
                "{metadata}"
            );
        }
        let good = artifact(b"OEVL", &cartesian(2, 1, 1, 2), &raw);
        assert!(
            decode_evaluation_artifact(&good[..good.len() - 3], 1).is_none(),
            "truncated"
        );
        let mut lying = good.clone();
        lying[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            decode_evaluation_artifact(&lying, 1).is_none(),
            "metadata length past the end"
        );
        lying[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            decode_evaluation_artifact(&lying, 1).is_none(),
            "both lengths at u32::MAX"
        );
        let mut bad_magic = good.clone();
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(decode_evaluation_artifact(&bad_magic, 1).is_none());
        assert!(decode_evaluation_artifact(&[0u8; 3], 1).is_none());
        let mut not_zlib = good;
        let at = not_zlib.len() - 4;
        not_zlib[at..].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        assert!(
            decode_evaluation_artifact(&not_zlib, 1).is_none(),
            "corrupt payload"
        );
    }

    /// A payload that inflates past the limit is refused, however small it
    /// arrives: 2 MiB of zeros compresses to a few kilobytes.
    #[test]
    fn a_decompression_bomb_is_refused() {
        let bomb = zlib(&vec![0u8; 2 << 20]);
        assert!(bomb.len() < 16 << 10, "the bomb is small: {}", bomb.len());
        assert!(inflate_at_most(&bomb, 1 << 20).is_none());
        assert_eq!(
            inflate_at_most(&bomb, 2 << 20).map(|r| r.len()),
            Some(2 << 20)
        );
        assert!(GAINTABLE_MAX_BYTES <= 256 << 20, "the decoder's limit");
    }

    pub(super) fn meta(version: u32, chunk_count: u64) -> String {
        serde_json::json!({ "version": version, "chunk_count": chunk_count }).to_string()
    }

    pub(super) fn chunk(version: u32, index: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = version.to_le_bytes().to_vec();
        out.extend_from_slice(&index.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn a_transfer_announcing_billions_of_chunks_is_refused() {
        let mut transfers = GainTableTransfers::default();
        let version = 0x5eed_0001;
        transfers.on_meta(&meta(version, 4_000_000_000));
        assert!(transfers.on_chunk(&chunk(version, 0, &[1, 2, 3])).is_none());
        // Nothing was registered: no NACK lists billions of indices.
        let later = Instant::now() + Duration::from_secs(5);
        assert_eq!(transfers.check_nack(later), []);
    }

    #[test]
    fn a_chunk_the_meta_did_not_announce_is_ignored() {
        let mut transfers = GainTableTransfers::default();
        let version = 0x5eed_0002;
        let whole = artifact(b"OEVL", &cartesian(2, 1, 1, 2), &floats(&[0.5; 8]));
        let (first, second) = whole.split_at(whole.len() / 2);
        transfers.on_meta(&meta(version, 2));
        assert!(transfers.on_chunk(&chunk(version, 0, first)).is_none());
        // Out of range: neither stored nor counted towards completion.
        assert!(transfers.on_chunk(&chunk(version, 7, b"junk")).is_none());
        assert!(
            transfers
                .on_chunk(&chunk(version, u32::MAX, b"junk"))
                .is_none()
        );
        let table = transfers
            .on_chunk(&chunk(version, 1, second))
            .expect("completes");
        assert_eq!(table.version(), version);
    }
}

#[cfg(test)]
pub(super) mod transfer_tests {
    use super::gaintable_untrusted_tests::{artifact, cartesian, chunk, floats, meta};
    use super::*;

    /// The meta of a small table and its two chunks.
    pub(in crate::osc) fn in_two_chunks(version: u32) -> (String, [Vec<u8>; 2]) {
        let whole = artifact(b"OEVL", &cartesian(2, 1, 1, 2), &floats(&[0.5; 8]));
        let (first, second) = whole.split_at(whole.len() / 2);
        let chunks = [chunk(version, 0, first), chunk(version, 1, second)];
        (meta(version, 2), chunks)
    }

    #[test]
    fn a_stalled_transfer_asks_for_what_is_missing_then_is_given_up() {
        let mut transfers = GainTableTransfers::default();
        let version = 0x5eed_0010;
        let before = Instant::now();
        transfers.on_meta(&meta(version, 4));
        assert!(transfers.on_chunk(&chunk(version, 2, b"some")).is_none());
        let early = before + GAINTABLE_NACK_TIMEOUT - Duration::from_millis(1);
        assert_eq!(transfers.check_nack(early), []);

        let mut at = Instant::now();
        for round in 1..=GAINTABLE_MAX_NACK_ROUNDS {
            at += GAINTABLE_NACK_TIMEOUT;
            let missing = vec![(version, vec![0, 1, 3])];
            assert_eq!(transfers.check_nack(at), missing, "round {round}");
            assert_eq!(transfers.check_nack(at), [], "once a round");
        }
        at += GAINTABLE_NACK_TIMEOUT;
        assert_eq!(transfers.check_nack(at), [], "no more");
        assert!(transfers.is_empty(), "given up");
    }

    #[test]
    fn past_the_limit_the_oldest_transfer_is_dropped() {
        let mut transfers = GainTableTransfers::default();
        let first = 0x5eed_0020;
        let mine = first..first + GAINTABLE_MAX_INFLIGHT as u32 + 1;
        for version in mine.clone() {
            transfers.on_meta(&meta(version, 1));
        }
        let at = Instant::now() + GAINTABLE_NACK_TIMEOUT;
        let left: Vec<u32> = transfers.check_nack(at).iter().map(|(v, _)| *v).collect();
        assert_eq!(left, mine.skip(1).collect::<Vec<_>>());
    }

    #[test]
    fn a_meta_said_again_restarts_its_own_transfer_only() {
        let mut transfers = GainTableTransfers::default();
        let (one, other) = (0x5eed_0030, 0x5eed_0031);
        let (one_meta, [one_first, one_second]) = in_two_chunks(one);
        let (other_meta, [other_first, other_second]) = in_two_chunks(other);
        transfers.on_meta(&one_meta);
        transfers.on_meta(&other_meta);
        assert!(transfers.on_chunk(&one_first).is_none());
        assert!(transfers.on_chunk(&other_first).is_none());
        transfers.on_meta(&one_meta);
        assert!(transfers.on_chunk(&one_second).is_none(), "from the start");
        assert!(transfers.on_chunk(&other_second).is_some(), "untouched");
        assert!(transfers.on_chunk(&one_first).is_some());
    }

    #[test]
    fn a_request_names_a_bounded_number_of_chunks() {
        let missing: Vec<u32> = (0..GAINTABLE_NACK_MAX_INDICES as u32 + 1).collect();
        let messages = gaintable_nack_messages(7, &missing);
        assert_eq!(
            messages.iter().map(Vec::len).collect::<Vec<_>>(),
            [GAINTABLE_NACK_MAX_INDICES + 1, 2]
        );
        assert_eq!(messages[1], [OscType::Int(7), OscType::Int(256)]);
    }
}
