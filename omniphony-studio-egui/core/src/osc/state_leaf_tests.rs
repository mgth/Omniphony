//! What the plain state values do, from the message to the model: for every
//! address of [`leaves`], the field it writes, what each argument leaves
//! there, that nothing else of the model moves, and the [`Change`] the UI is
//! told of.

use rosc::OscType;
use serde_json::{Value, json};

use super::dispatch::{Change, apply_event};
use super::parser::{CoordinateFormat, OscEvent, parse_osc_message};
use crate::model::app_state::AppState;
use crate::model::live::Live;
use crate::osc_contract::*;

/// The argument lists a number is sent as. The last ones are the limits.
fn numbers() -> Vec<OscType> {
    vec![
        OscType::Float(1.5),
        OscType::Double(2.5),
        OscType::Int(3),
        OscType::Long(-4),
        OscType::Float(0.0),
        OscType::Float(-3.75),
        OscType::Double(f64::MAX),
        OscType::Double(f64::MIN),
    ]
}

/// The texts a string is sent as.
const TEXTS: [&str; 7] = [
    "x",
    " padded ",
    "",
    " \t",
    r#"{"a":[1]}"#,
    "null",
    r#"{"a":"#,
];

/// Arguments that are not a number: such a message changes nothing.
fn not_numbers() -> Vec<Vec<OscType>> {
    vec![
        vec![],
        vec![OscType::String("1".into())],
        vec![OscType::Bool(true)],
        vec![OscType::Nil],
        vec![OscType::Float(f32::NAN)],
        vec![OscType::Double(f64::INFINITY)],
        vec![OscType::Double(f64::NEG_INFINITY)],
        vec![OscType::String("first".into()), OscType::Float(1.0)],
    ]
}

/// Arguments that are not a text: such a message changes nothing.
fn not_texts() -> Vec<Vec<OscType>> {
    vec![
        vec![],
        vec![OscType::Int(1)],
        vec![OscType::Float(1.0)],
        vec![OscType::Bool(true)],
        vec![OscType::Nil],
        vec![OscType::Blob(b"x".to_vec())],
        vec![OscType::Int(1), OscType::String("second".into())],
    ]
}

/// The address, the field it writes (a JSON pointer into [`dump`]), what the
/// UI is told, and what each of [`numbers`] or of [`TEXTS`] leaves there.
type Row = (&'static str, &'static str, Change, Read);

enum Read {
    Numbers(Value),
    Texts(Value),
}
use Read::{Numbers, Texts};

/// Every address whose message is one value for one field of the model.
#[rustfmt::skip]
fn leaves() -> Vec<Row> {
    // Zero is "not set", and so is what is below it.
    let sizes = || Numbers(json!([1, 2, 3, null, null, null, u32::MAX, null]));
    let flags = || Numbers(json!([true, true, true, true, false, true, true, true]));
    // An empty text is no text; any other is kept as it came.
    let texts = || Texts(json!(["x", " padded ", null, null, r#"{"a":[1]}"#, "null", r#"{"a":"#]));
    // Unreadable is no document, which is not a document that says `null`.
    let documents = || Texts(json!([[], [], [], [], [{"a": [1]}], [null], []]));
    vec![
        (STATE_LATENCY, "/latencyMs", Change::None,
            Numbers(json!([2, 3, 3, -4, 0, -4, i64::MAX, i64::MIN]))),
        (STATE_FRAME_DURATION_MS, "/frameDurationMs", Change::None,
            Numbers(json!([1.5, 2.5, 3.0, -4.0, 0.0, -3.75, f64::MAX, f64::MIN]))),
        (STATE_OSC_METERING, "/oscMeteringEnabled", Change::None,
            Numbers(json!([1, 1, 1, 1, 0, 1, 1, 1]))),

        (STATE_DIAG_SCHEMA, "/diagSchema", Change::Scene, documents()),
        (STATE_OBJECT_GENERATORS, "/live/object_generator_listings", Change::None, documents()),
        (STATE_PHANTOM, "/live/phantom_listing", Change::None, documents()),
        (STATE_OPTIONS_SCHEMA, "/live/options_schema", Change::None, documents()),
        (STATE_HOST_OPTIONS, "/live/host_options", Change::Snapshot, documents()),
        (STATE_OBJECT_TEST_CLIP, "/live/object_test_clip", Change::Snapshot, documents()),
        (STATE_RENDER_BRIDGES, "/renderBridges", Change::Snapshot,
            Texts(json!([null, null, null, null, {"requested": [], "bridges": []}, null, null]))),

        (STATE_RENDER_BRIDGE_PATH, "/renderBridgePath", Change::None, texts()),
        (STATE_RENDER_CONFIG_PATH, "/renderConfigPath", Change::None, texts()),
        (STATE_RENDER_CONFIG_STATUS, "/renderConfigStatus", Change::None, texts()),
        (STATE_RENDER_VERSION, "/renderVersion", Change::None, texts()),
        (STATE_RENDER_EXECUTABLE, "/renderExecutable", Change::None, texts()),
        (STATE_RENDER_ABI, "/renderAbi", Change::None, texts()),
        (STATE_RENDER_BRIDGE_API, "/renderBridgeApi", Change::None, texts()),
        (STATE_RENDER_BRIDGE_ERROR, "/renderBridgeError", Change::None, texts()),
        (STATE_LOG_LEVEL, "/logLevel", Change::Snapshot, texts()),

        (STATE_RENDER_EVALUATION_CARTESIAN_X_SIZE, "/vbapCartesian/xSize", Change::Snapshot, sizes()),
        (STATE_RENDER_EVALUATION_CARTESIAN_Y_SIZE, "/vbapCartesian/ySize", Change::Snapshot, sizes()),
        (STATE_RENDER_EVALUATION_CARTESIAN_Z_SIZE, "/vbapCartesian/zSize", Change::Snapshot, sizes()),
        // The one size where zero is a value.
        (STATE_RENDER_EVALUATION_CARTESIAN_Z_NEG_SIZE, "/vbapCartesian/zNegSize", Change::Snapshot,
            Numbers(json!([1, 2, 3, 0, 0, 0, u32::MAX, 0]))),
        (STATE_RENDER_EVALUATION_POLAR_AZIMUTH_RESOLUTION, "/vbapPolar/azimuthResolution", Change::Snapshot, sizes()),
        (STATE_RENDER_EVALUATION_POLAR_ELEVATION_RESOLUTION, "/vbapPolar/elevationResolution", Change::Snapshot, sizes()),
        (STATE_RENDER_EVALUATION_POLAR_DISTANCE_RES, "/vbapPolar/distanceRes", Change::Snapshot, sizes()),
        (STATE_RENDER_EVALUATION_POLAR_DISTANCE_MAX, "/vbapPolar/distanceMax", Change::Snapshot,
            Numbers(json!([1.5, 2.5, 3.0, null, null, null, f64::MAX, null]))),
        (STATE_RENDER_EVALUATION_POSITION_INTERPOLATION, "/vbapPolar/positionInterpolation", Change::Snapshot, flags()),
        (STATE_VBAP_ALLOW_NEGATIVE_Z, "/vbapAllowNegativeZ", Change::Snapshot, flags()),
    ]
}

/// The model as JSON: the `AppState`, and under `live` what is beside it and
/// could be written by mistake. An optional document is a list of none or
/// one, which keeps a `null` document apart from no document.
fn dump(live: &Live) -> Value {
    fn list(document: &Option<Value>) -> Value {
        document.iter().cloned().collect()
    }
    let mut dump = serde_json::to_value(&live.app).unwrap();
    dump["diagSchema"] = list(&live.app.latency.diag_schema);
    dump["live"] = json!({
        "object_generator_listings": list(&live.object_generator_listings),
        "phantom_listing": list(&live.phantom_listing),
        "options_schema": list(&live.options_schema),
        "host_options": list(&live.host_options),
        "object_test_clip": list(&live.object_test_clip),
        "overlay": list(&live.overlay),
        "gaintable_unavailable": list(&live.gaintable_unavailable),
        "render_bridges_edited": live.app.render_bridges_edited,
        "static_objects_confirmed": live.app.static_objects_confirmed,
        "drc_gain": live.drc_gain,
        "save_requested": live.save_requested,
        "log_lines": live.log.len(),
        "snapshot_epoch": live.snapshot_epoch,
    });
    dump
}

/// What a message changed, `None` when it is not an event.
fn receive(live: &mut Live, address: &str, args: &[OscType]) -> Option<Change> {
    parse_osc_message(address, args, CoordinateFormat::Cartesian).map(|ev| apply_event(live, ev))
}

/// A model that holds nothing yet, or a value in every field of [`leaves`]:
/// what a message clears shows only in the second.
fn start(filled: bool) -> Live {
    let mut live = Live::new(AppState::new(Vec::new()));
    for (address, _, _, read) in leaves().iter().filter(|_| filled) {
        let arg = match read {
            Numbers(_) => OscType::Int(77),
            Texts(_) => OscType::String(r#"{"seed":1}"#.into()),
        };
        assert!(receive(&mut live, address, &[arg]).is_some(), "{address}");
    }
    live
}

#[test]
fn a_plain_state_value_writes_its_field_and_nothing_else() {
    for (address, field, change, read) in leaves() {
        let (args, want, not_read) = match read {
            Numbers(want) => (numbers(), want, not_numbers()),
            Texts(want) => (
                TEXTS.map(|text| OscType::String(text.into())).to_vec(),
                want,
                not_texts(),
            ),
        };
        let want = want.as_array().unwrap().clone();
        assert_eq!(args.len(), want.len(), "{address}");
        // Each value alone, then with an argument too many.
        let more = [OscType::Float(9.0), OscType::String("more".into())];
        let read = args.iter().zip(&want).flat_map(|(arg, want)| {
            let alone = vec![arg.clone()];
            let followed = [&alone[..], &more[..]].concat();
            [(alone, Some(want.clone())), (followed, Some(want.clone()))]
        });
        let cases: Vec<_> = read
            .chain(not_read.into_iter().map(|args| (args, None)))
            .collect();
        for filled in [false, true] {
            for (args, want) in &cases {
                let mut live = start(filled);
                let mut expected = dump(&live);
                let got = receive(&mut live, address, args);
                assert_eq!(got, want.as_ref().map(|_| change), "{address} {args:?}");
                if let Some(want) = want {
                    *expected.pointer_mut(field).expect(field) = want.clone();
                    if change == Change::Snapshot {
                        let epoch = &mut expected["live"]["snapshot_epoch"];
                        *epoch = json!(epoch.as_u64().unwrap() + 1);
                    }
                }
                assert_same(&dump(&live), &expected, &format!("{address} {args:?}"));
            }
        }
    }
}

/// A row added to the parser's table without one here fails.
#[test]
fn every_plain_state_value_is_covered() {
    let mut covered = 0;
    for (address, _) in shapes::STATE {
        let sent = [OscType::Int(1), OscType::String("{}".into())];
        let leaf = sent.into_iter().any(|arg| {
            let event = parse_osc_message(address, &[arg], CoordinateFormat::Cartesian);
            matches!(event, Some(OscEvent::StateLeaf(_)))
        });
        let row = leaves().iter().any(|row| row.0 == *address);
        assert_eq!(leaf, row, "{address}");
        covered += usize::from(row);
    }
    assert_eq!(covered, leaves().len());
}

/// Fails on the first field that differs, by its name.
fn assert_same(got: &Value, want: &Value, case: &str) {
    match (got, want) {
        (Value::Object(got), Value::Object(want)) => {
            assert!(got.keys().eq(want.keys()), "{case}: other fields");
            for (key, got) in got {
                assert_same(got, &want[key], &format!("{case}: {key}"));
            }
        }
        _ => assert_eq!(got, want, "{case}"),
    }
}
