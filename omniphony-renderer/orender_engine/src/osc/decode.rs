//! The control listener's decoder: `rosc`'s, behind the contract's bound on
//! nesting.
//!
//! `rosc` decodes a bundle by recursion, one level of its stack per level of
//! nesting, and the value it builds for nested arrays is freed by recursion
//! too. Twenty bytes of datagram buy a level of bundle and two a level of
//! array, so the listener's 65,536-byte buffer holds thousands of either:
//! enough to overflow the listener thread's stack, which aborts the process.
//! One datagram from anyone who can reach the port does it.
//!
//! [`decode_datagram`] has the nesting read off the raw bytes first, without
//! recursing, and refuses the datagram past the contract's limit. The walk is
//! the contract crate's ([`nesting::check`]), where the Studio's listener
//! finds the same one; the tests that hold it to what `rosc` decodes are
//! here, where the decoder is.

use rosc::{OscError, OscPacket};
use runtime_control::osc_contract::nesting;

/// Decode a datagram received from the network: `rosc::decoder::decode_udp`,
/// refusing first what nests deeper than [`nesting::MAX_NESTING`], then a
/// bundle that does not decode whole ([`bundle_whole`]), and any message
/// whose type tags are malformed ([`type_tags_well_formed`]).
pub(crate) fn decode_datagram(datagram: &[u8]) -> Result<(&[u8], OscPacket), OscError> {
    nesting::check(datagram).map_err(OscError::BadPacket)?;
    let decoded = rosc::decoder::decode_udp(datagram)?;
    match &decoded {
        (_, OscPacket::Bundle(_)) => bundle_whole(datagram),
        (_, OscPacket::Message(_)) => type_tags_well_formed(datagram),
    }
    .map_err(OscError::BadPacket)?;
    Ok(decoded)
}

/// Refuse a message whose type-tag string does not open with `,`, or opens
/// an array it never closes. `rosc` skips the first character of the string
/// whatever it is, and drops the frames of arrays left open, keeping their
/// content as top-level arguments: `[ii` decodes as two integers. A control
/// (a guard among them) would then take arguments its sender never wrote.
/// An unknown tag, or a `]` with no `[`, `rosc` already refuses.
///
/// Called on a message `rosc` has decoded, so its address and type-tag
/// strings are terminated.
fn type_tags_well_formed(message: &[u8]) -> Result<(), &'static str> {
    let Some(address_end) = message.iter().position(|&b| b == 0) else {
        return Err("a message with no address");
    };
    // The address, its terminator and its padding to four bytes.
    let tags_start = (address_end + 4) & !3;
    let tags = message.get(tags_start..).unwrap_or_default();
    let tags = &tags[..tags.iter().position(|&b| b == 0).unwrap_or(tags.len())];
    let Some((b',', tags)) = tags.split_first() else {
        return Err("a message whose type tags do not open with ','");
    };
    let mut open = 0usize;
    for &tag in tags {
        match tag {
            b'[' => open += 1,
            b']' => {
                open = open
                    .checked_sub(1)
                    .ok_or("a message closing an array it never opened")?;
            }
            _ => {}
        }
    }
    if open != 0 {
        return Err("a message opening an array it never closes");
    }
    Ok(())
}

const BUNDLE_TAG: &[u8] = b"#bundle\0";

/// Refuse a bundle that is not framed whole, at any depth: one whose last
/// element is cut short or followed by stray bytes, or holding an element
/// that leaves bytes of its own frame unread. `rosc` decodes such a bundle
/// as the elements before the break, or takes an element without looking at
/// the rest of its frame, so what follows the break would go unseen: a guard
/// further on, or the end of what a guard was meant to cover. A bundle is
/// applied whole or not at all, by the guard and by every other route
/// (head tracking among them).
///
/// Called after the nesting check, so its recursion is bounded by
/// [`nesting::MAX_NESTING`]. Decodes each message a second time, on the
/// control path only.
fn bundle_whole(bundle: &[u8]) -> Result<(), &'static str> {
    // The tag, padded to four bytes as it is, and the time tag.
    let mut at = BUNDLE_TAG.len() + 8;
    if bundle.len() < at || !bundle.starts_with(BUNDLE_TAG) {
        return Err("a bundle cut short in its header");
    }
    while at < bundle.len() {
        let Some(size) = bundle.get(at..at + 4) else {
            return Err("a bundle element cut short in its size");
        };
        let size = u32::from_be_bytes(size.try_into().expect("four bytes")) as usize;
        let start = at + 4;
        let Some(element) = start
            .checked_add(size)
            .and_then(|end| bundle.get(start..end))
        else {
            return Err("a bundle element runs past its bundle");
        };
        if element.starts_with(BUNDLE_TAG) {
            bundle_whole(element)?;
        } else {
            match rosc::decoder::decode_udp(element) {
                Ok(([], OscPacket::Message(_))) => type_tags_well_formed(element)?,
                Ok((_, OscPacket::Message(_))) => {
                    return Err("a bundle element leaves bytes of its frame unread");
                }
                _ => return Err("a bundle element does not decode"),
            }
        }
        at = start + size;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesting::{MAX_NESTING, nested_arrays, nested_bundles};
    use rosc::{OscArray, OscBundle, OscMessage, OscTime, OscType};

    const TIME: OscTime = OscTime {
        seconds: 0,
        fractional: 1,
    };

    fn message(args: Vec<OscType>) -> OscPacket {
        OscPacket::Message(OscMessage {
            addr: "/a".into(),
            args,
        })
    }

    fn bundle(content: Vec<OscPacket>) -> OscPacket {
        OscPacket::Bundle(OscBundle {
            timetag: TIME,
            content,
        })
    }

    fn encoded(packet: &OscPacket) -> Vec<u8> {
        rosc::encoder::encode(packet).unwrap()
    }

    fn refusal(datagram: &[u8]) -> Option<String> {
        decode_datagram(datagram).err().map(|e| e.to_string())
    }

    /// How deep the bundles of a decoded packet nest, and its arrays. Only
    /// ever called on what [`decode_datagram`] let through.
    fn nesting(packet: &OscPacket) -> (usize, usize) {
        fn arrays(arg: &OscType) -> usize {
            match arg {
                OscType::Array(array) => 1 + array.content.iter().map(arrays).max().unwrap_or(0),
                _ => 0,
            }
        }
        match packet {
            OscPacket::Message(message) => (0, message.args.iter().map(arrays).max().unwrap_or(0)),
            OscPacket::Bundle(bundle) => {
                let inner = bundle.content.iter().map(nesting);
                let (bundles, arrays) = inner.fold((0, 0), |a, b| (a.0.max(b.0), a.1.max(b.1)));
                (1 + bundles, arrays)
            }
        }
    }

    #[test]
    fn bundles_decode_up_to_the_limit_and_no_deeper() {
        let at_the_limit = nested_bundles(MAX_NESTING);
        let (_, packet) = decode_datagram(&at_the_limit).expect("at the limit");
        assert_eq!(nesting(&packet), (MAX_NESTING, 0));

        let refused = refusal(&nested_bundles(MAX_NESTING + 1)).expect("past the limit");
        assert!(refused.contains("bundles nested too deep"), "{refused}");
        // As many levels as the listener's buffer holds: refused without the
        // recursion that would not return.
        assert!(refusal(&nested_bundles(3_276)).is_some());
    }

    #[test]
    fn arrays_decode_up_to_the_limit_and_no_deeper() {
        let at_the_limit = nested_arrays(MAX_NESTING);
        let (_, packet) = decode_datagram(&at_the_limit).expect("at the limit");
        assert_eq!(nesting(&packet), (0, MAX_NESTING));

        let refused = refusal(&nested_arrays(MAX_NESTING + 1)).expect("past the limit");
        assert!(refused.contains("arrays nested too deep"), "{refused}");
        assert!(refusal(&nested_arrays(32_000)).is_some());

        // Inside a bundle too, where the message is an element.
        let mut wrapped = nested_bundles(1);
        let deep = nested_arrays(MAX_NESTING + 1);
        wrapped.truncate(16);
        wrapped.extend_from_slice(&(deep.len() as u32).to_be_bytes());
        wrapped.extend_from_slice(&deep);
        assert!(refusal(&wrapped).is_some());
    }

    /// Depth is nesting, not count: a state snapshot is one bundle of many
    /// messages, and a client may send as many bundles side by side.
    #[test]
    fn many_bundles_side_by_side_are_not_deep() {
        let siblings = (0..500).map(|_| bundle(vec![message(vec![])])).collect();
        let datagram = encoded(&bundle(siblings));
        let (_, packet) = decode_datagram(&datagram).expect("two levels");
        assert_eq!(nesting(&packet), (2, 0));
    }

    /// Only the framing counts. A layout travels as JSON in a string, full of
    /// brackets, and a blob may hold any bytes, a bundle's included.
    #[test]
    fn brackets_and_bundle_tags_inside_arguments_are_not_nesting() {
        let json = "[".repeat(100) + &"]".repeat(100);
        let datagram = encoded(&message(vec![
            OscType::String(json.clone()),
            OscType::Blob(nested_bundles(100)),
        ]));
        let (_, packet) = decode_datagram(&datagram).expect("flat arguments");
        assert_eq!(nesting(&packet), (0, 0));
        assert_eq!(
            packet,
            message(vec![json.into(), OscType::Blob(nested_bundles(100))])
        );
    }

    /// The guarantee the listener relies on, against the decoder itself: over
    /// datagrams built at every depth around the limit, then cut short and
    /// corrupted, nothing is let through that decodes to more than
    /// [`MAX_NESTING`] levels, and no input makes the walk panic.
    #[test]
    fn nothing_deeper_than_the_limit_is_ever_let_through() {
        fn tree(bundles: usize, arrays: usize, seed: &mut u64) -> OscPacket {
            let mut array = OscType::Int(next(seed) as i32);
            for _ in 0..arrays {
                array = OscType::Array(OscArray {
                    content: vec![OscType::String("[x]".into()), array],
                });
            }
            let mut packet = message(vec![OscType::Float(1.0), array]);
            for _ in 0..bundles {
                let mut content = vec![message(vec![OscType::Blob(vec![b'['; 3])])];
                content.insert((next(seed) % 2) as usize, packet);
                packet = bundle(content);
            }
            packet
        }
        fn next(seed: &mut u64) -> u64 {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed
        }
        fn check(datagram: &[u8]) {
            if let Ok((_, packet)) = decode_datagram(datagram) {
                let (bundles, arrays) = nesting(&packet);
                assert!(
                    bundles <= MAX_NESTING && arrays <= MAX_NESTING,
                    "{bundles} bundles and {arrays} arrays deep was let through"
                );
            }
        }

        let mut seed = 0x9e37_79b9_7f4a_7c15;
        for bundles in 0..MAX_NESTING + 4 {
            for arrays in 0..MAX_NESTING + 4 {
                let packet = tree(bundles, arrays, &mut seed);
                let datagram = encoded(&packet);
                let within = bundles <= MAX_NESTING && arrays <= MAX_NESTING;
                assert_eq!(
                    decode_datagram(&datagram).is_ok(),
                    within,
                    "{bundles} bundles, {arrays} arrays"
                );
                for len in 0..datagram.len() {
                    check(&datagram[..len]);
                }
                for _ in 0..200 {
                    let mut corrupted = datagram.clone();
                    let at = (next(&mut seed) % corrupted.len() as u64) as usize;
                    corrupted[at] = next(&mut seed) as u8;
                    check(&corrupted);
                }
            }
        }
    }

    /// `bundle(content)` encoded, its element `index` given `extra` bytes
    /// more of frame than it fills (zeros, after the message): what `rosc`
    /// decodes as the message alone, the outer bundle reporting nothing
    /// left over.
    fn with_slack(content: Vec<OscPacket>, index: usize, extra: usize) -> Vec<u8> {
        let mut datagram = b"#bundle\0".to_vec();
        datagram.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        for (i, packet) in content.iter().enumerate() {
            let mut element = encoded(packet);
            if i == index {
                element.extend(std::iter::repeat_n(0, extra));
            }
            datagram.extend_from_slice(&(element.len() as u32).to_be_bytes());
            datagram.extend_from_slice(&element);
        }
        datagram
    }

    fn sensor(x: f32) -> OscPacket {
        OscPacket::Message(OscMessage {
            addr: "/android/rotationvector".into(),
            args: vec![OscType::Float(x), OscType::Float(0.0), OscType::Float(0.0)],
        })
    }

    /// A message element whose frame holds bytes the message leaves unread
    /// is refused, though `rosc` alone decodes the bundle with nothing left
    /// over.
    #[test]
    fn an_element_with_bytes_left_in_its_frame_is_refused() {
        let datagram = with_slack(vec![message(vec![]), message(vec![OscType::Int(1)])], 0, 4);
        let (rest, _) = rosc::decoder::decode_udp(&datagram).expect("rosc takes it");
        assert!(rest.is_empty(), "rosc reports nothing left over");
        assert!(refusal(&datagram).is_some());
        assert!(decode_datagram(&with_slack(vec![message(vec![])], 0, 0)).is_ok());
    }

    /// A bundle whose later element is cut short decodes, with `rosc`, as
    /// its earlier elements: refused whole, whatever was cut.
    #[test]
    fn a_bundle_cut_in_a_later_element_is_refused() {
        let whole = encoded(&bundle(vec![
            message(vec![]),
            message(vec![OscType::Int(1)]),
        ]));
        assert!(decode_datagram(&whole).is_ok());
        for cut in 1..12 {
            assert!(
                refusal(&whole[..whole.len() - cut]).is_some(),
                "cut by {cut}"
            );
        }
        // Stray bytes after the last element: as much refused.
        let mut stray = whole.clone();
        stray.extend_from_slice(&[0, 0, 0, 1]);
        assert!(refusal(&stray).is_some());
    }

    /// The same, one bundle down: an element with slack, or cut short,
    /// inside a nested bundle refuses the datagram.
    #[test]
    fn a_nested_bundle_not_framed_whole_is_refused() {
        let inner = with_slack(vec![message(vec![])], 0, 4);
        let mut datagram = encoded(&bundle(vec![message(vec![])]));
        datagram.extend_from_slice(&(inner.len() as u32).to_be_bytes());
        datagram.extend_from_slice(&inner);
        assert!(refusal(&datagram).is_some());

        let whole_inner = encoded(&bundle(vec![
            message(vec![]),
            message(vec![OscType::Int(1)]),
        ]));
        let mut datagram = encoded(&bundle(vec![message(vec![])]));
        let cut_inner = &whole_inner[..whole_inner.len() - 4];
        datagram.extend_from_slice(&(cut_inner.len() as u32).to_be_bytes());
        datagram.extend_from_slice(cut_inner);
        assert!(refusal(&datagram).is_some());

        let nested = encoded(&bundle(vec![
            message(vec![]),
            bundle(vec![message(vec![])]),
        ]));
        assert!(decode_datagram(&nested).is_ok());
    }

    /// A head-tracking feed comes as bundles too, and is routed by what
    /// decodes: a sensor reading followed by a broken element is refused
    /// before any route sees the reading, as a guarded bundle is.
    #[test]
    fn a_sensor_bundle_not_framed_whole_is_refused() {
        let whole = encoded(&bundle(vec![sensor(0.5), sensor(0.6)]));
        assert!(decode_datagram(&whole).is_ok());
        assert!(refusal(&whole[..whole.len() - 4]).is_some());
        assert!(refusal(&with_slack(vec![sensor(0.5), sensor(0.6)], 0, 8)).is_some());
    }

    /// `message` encoded, its type-tag string replaced by `tags` (padded as
    /// the encoder pads it), the arguments left as they were.
    fn with_tags(message: &OscPacket, tags: &[u8]) -> Vec<u8> {
        let encoded = encoded(message);
        let address_end = encoded.iter().position(|&b| b == 0).unwrap();
        let tags_start = (address_end + 4) & !3;
        let old_end = encoded[tags_start..].iter().position(|&b| b == 0).unwrap() + tags_start;
        let args_start = (old_end + 4) & !3;
        let mut out = encoded[..tags_start].to_vec();
        out.extend_from_slice(tags);
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        out.extend_from_slice(&encoded[args_start..]);
        out
    }

    fn element_of(element: &[u8]) -> Vec<u8> {
        let mut datagram = encoded(&bundle(vec![message(vec![])]));
        datagram.extend_from_slice(&(element.len() as u32).to_be_bytes());
        datagram.extend_from_slice(element);
        datagram
    }

    /// `rosc` reads type tags leniently: it skips their first character
    /// whatever it is, and an array left open hands its content up as
    /// top-level arguments. Both would give a control (a guard among them)
    /// arguments its sender never wrote: refused, alone, as a bundle's
    /// element, and one bundle down.
    #[test]
    fn malformed_type_tags_are_refused() {
        let two = message(vec![OscType::Int(1), OscType::Int(2)]);
        for tags in [&b"[ii"[..], b",[ii", b",i[i", b"xii", b"ii", b"", b"[[ii]"] {
            let lone = with_tags(&two, tags);
            if let Ok((_, OscPacket::Message(m))) = rosc::decoder::decode_udp(&lone) {
                // What rosc alone would let through.
                assert!(m.args.len() <= 2, "{m:?}");
            }
            let shown = String::from_utf8_lossy(tags);
            assert!(refusal(&lone).is_some(), "alone: {shown}");
            assert!(refusal(&element_of(&lone)).is_some(), "element: {shown}");
            let nested = element_of(&element_of(&lone));
            assert!(refusal(&nested).is_some(), "nested: {shown}");
        }
        // The shapes rosc itself refuses stay refused.
        assert!(refusal(&with_tags(&two, b",ii]")).is_some());
        // What a well-formed sender writes still decodes.
        assert_eq!(decode_datagram(&with_tags(&two, b",ii")).unwrap().1, two);
        let array = message(vec![OscType::Array(OscArray {
            content: vec![OscType::Int(1), OscType::Int(2)],
        })]);
        assert!(decode_datagram(&encoded(&array)).is_ok());
        assert!(decode_datagram(&element_of(&encoded(&array))).is_ok());
        assert!(decode_datagram(&encoded(&message(vec![]))).is_ok());
    }

    /// Why the check is needed: `rosc` alone decodes both shapes as two
    /// integers, a guard's arguments, from an array left open and from tags
    /// whose comma was replaced.
    #[test]
    fn rosc_alone_takes_the_malformed_shapes() {
        let two = message(vec![OscType::Int(1), OscType::Int(2)]);
        for tags in [&b",[ii"[..], b"xii"] {
            let (_, packet) = rosc::decoder::decode_udp(&with_tags(&two, tags)).unwrap();
            assert_eq!(packet, two, "{}", String::from_utf8_lossy(tags));
            assert!(refusal(&with_tags(&two, tags)).is_some());
        }
    }
}
