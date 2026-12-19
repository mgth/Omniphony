//! Gain-table chunking at both sizes (#680, step 3).

use super::*;

fn chunks(updates: &[BroadcastUpdate]) -> Vec<(u32, Vec<u8>)> {
    updates
        .iter()
        .filter_map(|u| match &u.value {
            BroadcastValue::Blob(blob) => Some((
                u32::from_le_bytes(blob[4..8].try_into().unwrap()),
                blob[8..].to_vec(),
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn a_table_chunks_back_to_itself_at_either_size() {
    let table: Vec<u8> = (0..(3 << 19)).map(|i| (i * 7 % 251) as u8).collect();
    for (size, count) in [
        (GAINTABLE_CHUNK_BYTES, 1536),
        (GAINTABLE_STREAM_CHUNK_BYTES, 3),
    ] {
        let updates = gaintable_chunk_broadcasts(&table, None, size);
        let BroadcastValue::String(meta) = &updates[0].value else {
            panic!("meta first")
        };
        let meta: serde_json::Value = serde_json::from_str(meta).unwrap();
        assert_eq!(meta["chunk_count"], count);
        assert_eq!(meta["chunk_bytes"], size);
        let chunks = chunks(&updates);
        assert_eq!(chunks.len(), count);
        let joined: Vec<u8> = chunks.into_iter().flat_map(|(_, bytes)| bytes).collect();
        assert_eq!(joined, table);
    }
}

/// A NACK is answered with the chunks of the same chunking.
#[test]
fn a_nack_resends_the_chunks_of_that_size() {
    let table = vec![9u8; GAINTABLE_STREAM_CHUNK_BYTES * 2 + 10];
    let version = gaintable_version(&table);
    let resent = chunks(&gaintable_chunk_broadcasts(
        &table,
        Some((version, vec![2])),
        GAINTABLE_STREAM_CHUNK_BYTES,
    ));
    assert_eq!(resent, [(2, vec![9u8; 10])]);
}
