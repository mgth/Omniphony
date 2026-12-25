use super::*;

fn settings(room: &str) -> TableSettings {
    let mut settings = TableSettings::default();
    settings.push("backend", "vbap");
    settings.push("room_ratio", room);
    settings.push_coordinates("speaker 0 at", &[-0.5, 0.866_025_4, 0.0]);
    settings
}

/// Gains no two of which are equal, with the bit patterns a decimal or a
/// lossy step would lose.
fn gains(count: usize, seed: u32) -> Vec<f32> {
    let mut gains: Vec<f32> = (0..count as u32)
        .map(|i| f32::from_bits(0x3e00_0001 + seed * 0x1_0000 + i))
        .collect();
    gains[0] = -0.0;
    gains[1] = f32::MIN_POSITIVE / 4.0;
    gains
}

fn bits(steps: &[Vec<f32>]) -> Vec<Vec<u32>> {
    steps
        .iter()
        .map(|step| step.iter().map(|gain| gain.to_bits()).collect())
        .collect()
}

/// A file of two bands, the second with three size steps.
fn two_bands() -> (GainTables, Vec<f32>, [Vec<f32>; 3]) {
    let first = gains(5000, 0);
    let second = [gains(1500, 1), gains(1500, 2), gains(1500, 3)];
    let mut tables = GainTables::default();
    tables.add(&settings("1 2 0.5"), &[&first]).unwrap();
    tables
        .add(&settings("1 1 1"), &[&second[0], &second[1], &second[2]])
        .unwrap();
    (tables, first, second)
}

/// `bytes` with its checksum made right again: what an edit past the checksum
/// looks like to the reader.
fn resealed(mut bytes: Vec<u8>) -> Vec<u8> {
    let sum = crc(&bytes[12..]).to_le_bytes();
    bytes[8..12].copy_from_slice(&sum);
    bytes
}

/// A file with `header` as it is given, and `payload` after it.
fn file(header: &str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
    bytes.extend_from_slice(header.as_bytes());
    bytes.extend_from_slice(payload);
    resealed(bytes)
}

fn header(tables: &str) -> String {
    format!(
        r#"{{"generator":"x","gain_model_revision":{GAIN_MODEL_REVISION},"tables":[{tables}]}}"#
    )
}

fn refusal(bytes: Vec<u8>) -> String {
    match GainTables::from_bytes(bytes) {
        Ok(_) => panic!("the file was accepted"),
        Err(error) => format!("{error:#}"),
    }
}

#[test]
fn a_file_gives_back_the_bits_of_every_band_and_size_step() {
    let (tables, first, second) = two_bands();
    let read = GainTables::from_bytes(tables.to_bytes().unwrap()).unwrap();
    assert_eq!(read.len(), 2);
    let Lookup::Found(steps) = read.lookup(&settings("1 2 0.5"), 1, 5000).unwrap() else {
        panic!("the first band is in the file");
    };
    assert_eq!(bits(&steps), bits(&[first]));
    let Lookup::Found(steps) = read.lookup(&settings("1 1 1"), 3, 1500).unwrap() else {
        panic!("the second band is in the file");
    };
    assert_eq!(bits(&steps), bits(&second));
}

/// The same tables make the same file: one generated twice can be compared.
#[test]
fn the_file_depends_on_the_tables_alone() {
    let bytes = two_bands().0.to_bytes().unwrap();
    assert_eq!(bytes, two_bands().0.to_bytes().unwrap());
    let read = GainTables::from_bytes(bytes.clone()).unwrap();
    assert_eq!(read.to_bytes().unwrap(), bytes);
}

/// Tables of one gain, each under its settings.
fn tables_of(settings: &[&TableSettings]) -> GainTables {
    let mut tables = GainTables::default();
    for settings in settings {
        tables.add(settings, &[&[1.0]]).unwrap();
    }
    tables
}

/// The settings two texts of which are given: `name=value` pairs.
fn named(pairs: &[(&str, &str)]) -> TableSettings {
    let mut settings = TableSettings::default();
    for (name, value) in pairs {
        settings.push(*name, value);
    }
    settings
}

/// What a message says to look at is the table nearest to the one wanted.
#[test]
fn the_differences_are_those_of_the_closest_table() {
    let far = named(&[("room", "2"), ("curve", "2")]);
    let near = named(&[("room", "1"), ("curve", "2")]);
    let wanted = named(&[("room", "1"), ("curve", "1")]);
    for tables in [tables_of(&[&far, &near]), tables_of(&[&near, &far])] {
        let Lookup::Differs(differences) = tables.lookup(&wanted, 1, 1).unwrap() else {
            panic!("neither is the one wanted");
        };
        assert_eq!(differences.len(), 1, "{differences:?}");
        assert_eq!(differences[0].name, "curve");
    }
}

/// The order of the settings is no setting.
#[test]
fn settings_in_another_order_are_the_same() {
    let tables = tables_of(&[&named(&[("room", "1"), ("curve", "2")])]);
    let found = tables.lookup(&named(&[("curve", "2"), ("room", "1")]), 1, 1);
    assert!(matches!(found.unwrap(), Lookup::Found(_)));
}

/// Of two settings of one name only one would be compared.
#[test]
fn two_settings_of_one_name_are_refused() {
    let twice = named(&[("room", "1"), ("room", "2")]);
    assert!(GainTables::default().add(&twice, &[&[1.0]]).is_err());
    let table = r#"{"settings":[["room","1"],["room","2"]],"steps":1,"gains":1,"bytes":0}"#;
    let message = refusal(file(&header(table), &[]));
    assert!(message.contains("two settings of one name"), "{message}");
}

#[test]
fn a_table_is_only_given_for_the_settings_it_was_sampled_with() {
    let tables = two_bands().0;
    let lookup = tables.lookup(&settings("1 2 0.6"), 1, 5000).unwrap();
    let Lookup::Differs(differences) = lookup else {
        panic!("no table has this room");
    };
    assert_eq!(
        differences
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["room_ratio is 1 2 0.6 here and 1 2 0.5 in the file"]
    );
}

/// A setting only one side has is a difference, whichever side it is on.
#[test]
fn a_setting_one_side_lacks_is_a_difference() {
    let mut more = settings("1 2 0.5");
    more.push("curve", 2);
    let mut tables = GainTables::default();
    tables.add(&settings("1 2 0.5"), &[&[1.0]]).unwrap();
    let missing = Difference {
        name: "curve".into(),
        wanted: Some("2".into()),
        stored: None,
    };
    assert_eq!(
        tables.lookup(&more, 1, 1).unwrap(),
        Lookup::Differs(vec![missing])
    );

    let mut tables = GainTables::default();
    tables.add(&more, &[&[1.0]]).unwrap();
    let extra = Difference {
        name: "curve".into(),
        wanted: None,
        stored: Some("2".into()),
    };
    assert_eq!(
        tables.lookup(&settings("1 2 0.5"), 1, 1).unwrap(),
        Lookup::Differs(vec![extra])
    );
}

#[test]
fn an_empty_set_has_no_table() {
    let tables = GainTables::from_bytes(GainTables::default().to_bytes().unwrap()).unwrap();
    assert!(tables.is_empty());
    assert_eq!(
        tables.lookup(&settings("1 1 1"), 1, 1).unwrap(),
        Lookup::Differs(Vec::new())
    );
}

/// The last bit of a converted coordinate is the platform's; an edit of the
/// layout, however small, is not. Any other number has to be the same.
#[test]
fn only_coordinates_may_differ_in_the_last_bit() {
    let with = |x: f32, ratio: f32| {
        let mut settings = TableSettings::default();
        settings.push_coordinates("speaker 0 at", &[x, 0.0]);
        settings.push("ratio", ratio);
        settings
    };
    let mut tables = GainTables::default();
    tables.add(&with(0.7, 0.7), &[&[1.0]]).unwrap();
    let found = |settings: &TableSettings| {
        matches!(tables.lookup(settings, 1, 1).unwrap(), Lookup::Found(_))
    };
    assert!(found(&with(0.7f32.next_up(), 0.7)));
    assert!(!found(&with(0.700_003, 0.7)));
    assert!(!found(&with(0.7, 0.7f32.next_up())));

    let mut fewer = TableSettings::default();
    fewer.push_coordinates("speaker 0 at", &[0.7]);
    fewer.push("ratio", 0.7f32);
    assert!(!found(&fewer));
}

#[test]
fn a_table_added_twice_is_kept_once() {
    let mut tables = GainTables::default();
    tables.add(&settings("1 1 1"), &[&[1.0]]).unwrap();
    tables.add(&settings("1 1 1"), &[&[1.0]]).unwrap();
    assert_eq!(tables.len(), 1);
    // The settings do not say all that shapes a table.
    assert!(tables.add(&settings("1 1 1"), &[&[1.0, 1.0]]).is_err());
}

#[test]
fn a_table_without_gains_or_with_uneven_steps_is_not_added() {
    let mut tables = GainTables::default();
    assert!(tables.add(&settings("1 1 1"), &[]).is_err());
    assert!(tables.add(&settings("1 1 1"), &[&[]]).is_err());
    assert!(
        tables
            .add(&settings("1 1 1"), &[&[1.0], &[1.0, 2.0]])
            .is_err()
    );
    assert!(tables.is_empty());
}

#[test]
fn a_file_of_another_kind_or_version_says_so() {
    assert!(refusal(Vec::new()).contains("not a gain table file"));
    assert!(refusal(b"RIFF....".to_vec()).contains("not a gain table file"));
    let mut old = two_bands().0.to_bytes().unwrap();
    old[4] = 1;
    assert!(refusal(old).contains("format version 1, this build reads version 2"));
}

/// A section added to the header later does not make the tables unreadable to
/// this build.
#[test]
fn a_header_section_this_build_does_not_know_is_ignored() {
    let bytes = two_bands().0.to_bytes().unwrap();
    let header_end = PREAMBLE_BYTES + word(&bytes, 12).unwrap() as usize;
    let known = std::str::from_utf8(&bytes[PREAMBLE_BYTES..header_end]).unwrap();
    let extended = known.replacen('{', r#"{"config":{"render":{"osc":false}},"#, 1);
    let read = GainTables::from_bytes(file(&extended, &bytes[header_end..])).unwrap();
    let found = read.lookup(&settings("1 2 0.5"), 1, 5000).unwrap();
    assert!(matches!(found, Lookup::Found(_)));
}

/// The length of the header is the file's word: it is bounded before the header
/// is parsed, however long the file is.
#[test]
fn a_header_too_long_is_refused_unread() {
    let header = " ".repeat((4 << 20) + 1);
    let error = GainTables::from_bytes(file(&header, &[])).err().unwrap();
    assert!(
        error.to_string().contains("the header is too long"),
        "{error}"
    );
}

#[test]
fn a_file_of_other_gain_models_is_stale() {
    let stale = r#"{"generator":"0.8.0","gain_model_revision":0,"tables":[]}"#;
    let message = refusal(file(stale, &[]));
    assert!(message.contains("made by Omniphony 0.8.0"), "{message}");

    // What the file says of itself is not printed as it is.
    let long = "x".repeat(5000);
    let odd = format!(r#"{{"generator":"\u001b[2J{long}","gain_model_revision":0,"tables":[]}}"#);
    let message = refusal(file(&odd, &[]));
    assert!(
        !message.contains('\u{1b}') && message.len() < 500,
        "{message}"
    );
}

/// Whatever is cut off or changed, the file is refused, and never read past
/// its end.
#[test]
fn a_truncated_or_damaged_file_is_refused() {
    let mut tables = GainTables::default();
    tables.add(&settings("1 1 1"), &[&gains(64, 0)]).unwrap();
    let bytes = tables.to_bytes().unwrap();
    for len in 0..bytes.len() {
        refusal(bytes[..len].to_vec());
    }
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x10;
        refusal(damaged);
    }
    let mut longer = bytes;
    longer.push(0);
    assert!(refusal(longer).contains("damaged"));
}

/// Lengths a well-sealed file declares past what it holds.
#[test]
fn declared_lengths_are_checked_against_the_file() {
    let mut bytes = file(&header(""), &[]);
    bytes[12..16].copy_from_slice(&1_000_000u32.to_le_bytes());
    assert!(refusal(resealed(bytes.clone())).contains("past the end"));
    bytes[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(refusal(resealed(bytes.clone())).contains("header is too long"));
    bytes[12..16].copy_from_slice(&(MAX_HEADER_BYTES as u32 + 1).to_le_bytes());
    assert!(refusal(resealed(bytes)).contains("header is too long"));

    for length in [4, usize::MAX] {
        let table = format!(r#"{{"settings":[],"steps":1,"gains":1,"bytes":{length}}}"#);
        let message = refusal(file(&header(&table), &[0; 3]));
        assert!(message.contains("past the end"), "{message}");
    }
    let message = refusal(file(&header(""), &[0]));
    assert!(message.contains("after the last table"), "{message}");
    let table = r#"{"settings":[],"steps":1,"gains":1,"bytes":0}"#;
    let message = refusal(file(&header(&vec![table; MAX_TABLES + 1].join(",")), &[]));
    assert!(message.contains("too many tables"), "{message}");
    let message = refusal(file("{", &[]));
    assert!(message.contains("unreadable header"), "{message}");
}

/// A table whose contents are not what the renderer computed for it: the
/// memory taken is the renderer's figure, whatever the file declares.
#[test]
fn a_table_that_is_not_its_declared_size_is_refused() {
    let error = |tables: &GainTables, steps, gains| {
        let error = tables
            .lookup(&settings("1 1 1"), steps, gains)
            .expect_err("refused");
        format!("{error:#}")
    };
    let mut tables = GainTables::default();
    tables.add(&settings("1 1 1"), &[&gains(64, 0)]).unwrap();
    assert!(error(&tables, 1, 65).contains("1 x 64 gains"));
    assert!(error(&tables, 2, 64).contains("1 x 64 gains"));

    // The entry declares fewer gains than the stream inflates to: a bomb is
    // stopped at the size asked for.
    tables.tables[0].gains = 32;
    assert!(error(&tables, 1, 32).contains("more gains than it says"));
    // More than it holds, by a lot.
    tables.tables[0].gains = 1 << 20;
    assert!(error(&tables, 1, 1 << 20).contains("damaged table"));
}

/// A stream that ends before its table does.
#[test]
fn bytes_after_a_table_s_gains_are_refused() {
    let mut tables = tables_of(&[&settings("1 1 1")]);
    tables.bytes.push(0);
    tables.tables[0].payload.end += 1;
    let error = tables
        .lookup(&settings("1 1 1"), 1, 1)
        .expect_err("refused");
    assert!(error.to_string().contains("after its gains"), "{error}");
}

/// What is written can be read back.
#[test]
fn a_header_too_long_to_read_is_not_written() {
    let long = "1".repeat(MAX_HEADER_BYTES);
    let tables = tables_of(&[&named(&[("room", &long)])]);
    assert!(tables.to_bytes().is_err());
}

/// Neither written nor read.
#[test]
fn a_gain_that_is_no_number_is_refused() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut tables = GainTables::default();
        let error = tables
            .add(&settings("1 1 1"), &[&[0.5, bad]])
            .expect_err("refused");
        assert!(error.to_string().contains("no number"), "{error}");
        assert!(tables.is_empty());

        tables.add(&settings("1 1 1"), &[&[0.5, 1.0]]).unwrap();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
        encoder.write_all(&0.5f32.to_le_bytes()).unwrap();
        encoder.write_all(&bad.to_le_bytes()).unwrap();
        tables.bytes = encoder.finish().unwrap();
        tables.tables[0].payload = 0..tables.bytes.len();
        let error = tables
            .lookup(&settings("1 1 1"), 1, 2)
            .expect_err("refused");
        assert!(error.to_string().contains("no number"), "{error}");
    }
}

#[test]
fn a_file_is_read_by_its_path_and_named_in_the_error() {
    let dir = crate::test_support::TempDir::new("gain-table-file");
    let path = dir.join("room.vbap");
    let missing = GainTables::read(&path).err().expect("no such file");
    assert!(format!("{missing:#}").contains("room.vbap"));
    std::fs::write(&path, two_bands().0.to_bytes().unwrap()).unwrap();
    assert_eq!(GainTables::read(&path).unwrap().len(), 2);

    // Never read whole: a folder, a file over the bound.
    let folder = GainTables::read(&dir).err().expect("a folder");
    assert!(format!("{folder:#}").contains("not a regular file"));
    let huge = std::fs::File::create(&path).unwrap();
    huge.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
    let huge = GainTables::read(&path).err().expect("too large");
    assert!(format!("{huge:#}").contains("larger than 256 MiB"));
}

#[test]
fn a_file_read_ahead_is_used_once_and_only_for_its_path() {
    let dir = crate::test_support::TempDir::new("gain-table-ahead");
    let bytes = two_bands().0.to_bytes().unwrap();
    for name in ["room.vbap", "other.vbap"] {
        std::fs::write(dir.join(name), &bytes).unwrap();
    }
    let of = |render: &RenderConfig| TableFile::of(render).expect("a path").expect("a file");
    let ahead = || {
        Some(ReadAhead::new(
            TableFile::read(&dir.join("room.vbap")).unwrap(),
        ))
    };
    let mut render = RenderConfig {
        vbap_table: Some(dir.join("room.vbap")),
        table_read_ahead: ahead(),
        ..RenderConfig::default()
    };
    let copy = render.clone();
    assert_eq!(files_read_by(|| drop(of(&copy))), 0);
    assert_eq!(
        files_read_by(|| drop(of(&render))),
        1,
        "the copy has used it"
    );

    render.table_read_ahead = ahead();
    render.vbap_table = Some(dir.join("other.vbap"));
    let mut path = None;
    let read = files_read_by(|| path = Some(of(&render).path().to_path_buf()));
    assert_eq!((read, path), (1, render.vbap_table.clone()));
    render.vbap_table = None;
    assert!(TableFile::of(&render).is_none());
}
