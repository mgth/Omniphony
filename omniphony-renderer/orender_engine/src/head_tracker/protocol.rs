//! The helper's stdout protocol, one event per line:
//!
//! - `P <x> <y> <z> <w>`: a unit quaternion in the tracker's sensor frame,
//!   in the order of the OSC `quat` format. The engine applies its own
//!   recenter, axis calibration and smoothing, as for an OSC pose.
//! - `S <json>`: the helper's status, `{"state": "starting" | "scanning" |
//!   "connecting" | "waiting" | "receiving" | "stale" | "error", "device":
//!   string|null, "battery": number|null, "message": string|null}`, the
//!   battery a percentage: a value outside 0 to 100 reads as unknown.
//!
//! Anything else is ignored, so the helper may print a banner, and a later
//! helper may add line kinds without breaking an older engine.

use renderer::binaural::{HeadPose, HeadTrackingFormat};

/// What the helper says it is doing (the `state` of an `S` line). The engine
/// publishes no helper status in this revision (`binaural.tracking.helper`
/// stays `off`); the supervisor that starts the helper maps these onto it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperState {
    Starting,
    Scanning,
    Connecting,
    Waiting,
    Receiving,
    Stale,
    Error,
}

impl HelperState {
    /// The helper's word for the state; `off` and `missing` are the
    /// engine's own and never the helper's, so they read as nothing.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "starting" => Self::Starting,
            "scanning" => Self::Scanning,
            "connecting" => Self::Connecting,
            "waiting" => Self::Waiting,
            "receiving" => Self::Receiving,
            "stale" => Self::Stale,
            "error" => Self::Error,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Scanning => "scanning",
            Self::Connecting => "connecting",
            Self::Waiting => "waiting",
            Self::Receiving => "receiving",
            Self::Stale => "stale",
            Self::Error => "error",
        }
    }
}

/// One status line of the helper.
#[derive(Debug, Clone, PartialEq)]
pub struct HelperStatus {
    pub state: HelperState,
    /// Device name, when the helper knows it.
    pub device: Option<String>,
    /// Battery level in percent, when known.
    pub battery: Option<f32>,
    /// Human-readable detail: what failed, what is awaited.
    pub message: Option<String>,
}

/// One parsed stdout line.
#[derive(Debug, Clone, PartialEq)]
pub enum HelperLine {
    Pose(HeadPose),
    Status(HelperStatus),
    /// Not a protocol line, or a malformed one.
    Other,
}

/// Parse one line (with or without its line ending).
pub fn parse_line(line: &str) -> HelperLine {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(rest) = line.strip_prefix("P ") {
        return parse_pose(rest).map_or(HelperLine::Other, HelperLine::Pose);
    }
    if let Some(rest) = line.strip_prefix("S ") {
        return parse_status(rest).map_or(HelperLine::Other, HelperLine::Status);
    }
    HelperLine::Other
}

fn parse_pose(rest: &str) -> Option<HeadPose> {
    let mut values = [0.0f32; 4];
    let mut fields = rest.split_ascii_whitespace();
    for value in values.iter_mut() {
        *value = fields
            .next()?
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())?;
    }
    if fields.next().is_some() {
        return None;
    }
    // The OSC rule: a zero quaternion, or one whose norm overflows, carries
    // no orientation and is no pose.
    HeadTrackingFormat::Quat.parse(&values)
}

/// Each field is decoded on its own ([`field`]): a value this engine cannot
/// read (a number beyond an `f64`, a wrong type), in an optional field or in
/// a field it does not know, loses that field only, never the state.
fn parse_status(rest: &str) -> Option<HelperStatus> {
    let rest = rest.trim();
    // `off` and `missing` are the engine's own words, never the helper's:
    // `HelperState::parse` does not know them.
    let state = HelperState::parse(&field::<String>(rest, "state")?)?;
    // Surrounding whitespace is no part of a name or a message, and a text
    // with nothing else is none: a blank device name is no name (the
    // engine compares names to tell devices apart).
    let text = |key: &str| {
        let value = field::<String>(rest, key)?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.chars().take(MAX_TEXT_CHARS).collect::<String>())
    };
    Some(HelperStatus {
        state,
        device: text("device"),
        battery: field::<f64>(rest, "battery")
            .filter(|v| (0.0..=100.0).contains(v))
            // `-0.0` passes the bound: shown as 0, not "-0".
            .map(|v| v.abs() as f32),
        message: text("message"),
    })
}

/// The value of `key` in the JSON object `json`, read as a `T`; every other
/// field is skipped unread (its numbers are not converted). `None` when
/// `json` is no object, `key` is absent, or its value is no `T`. A key given
/// twice counts by its last value; one of its values that is no `T` makes it
/// `None`.
fn field<T: serde::de::DeserializeOwned>(json: &str, key: &str) -> Option<T> {
    use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
    use std::marker::PhantomData;

    struct Field<'k, T>(&'k str, PhantomData<T>);

    impl<'de, T: serde::de::DeserializeOwned> Visitor<'de> for Field<'_, T> {
        type Value = Option<T>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Option<T>, M::Error> {
            let mut found = None;
            while let Some(name) = map.next_key::<String>()? {
                if name == self.0 {
                    found = Some(map.next_value::<T>()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(found)
        }
    }

    impl<'de, T: serde::de::DeserializeOwned> DeserializeSeed<'de> for Field<'_, T> {
        type Value = Option<T>;

        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Option<T>, D::Error> {
            d.deserialize_map(self)
        }
    }

    let mut de = serde_json::Deserializer::from_str(json);
    let value = Field(key, PhantomData).deserialize(&mut de).ok()?;
    de.end().ok()?;
    value
}

/// A device name or message longer than this is cut: it is shown, not read.
const MAX_TEXT_CHARS: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pose_line_is_a_quaternion_in_quat_order() {
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let HelperLine::Pose(pose) = parse_line("P 0 0 0.70710677 0.70710677\n") else {
            panic!("not a pose");
        };
        assert_eq!(pose, HeadPose::from_quat(h, 0.0, 0.0, h));
        // CRLF, scientific notation, extra spaces.
        assert!(matches!(
            parse_line("P  1e-1 0 0   0.99\r\n"),
            HelperLine::Pose(_)
        ));
    }

    #[test]
    fn malformed_poses_are_ignored() {
        for line in [
            "P",
            "P 0 0 1",
            "P 0 0 0 1 5",
            "P a b c d",
            "P 0 0 0 NaN",
            "P 0 0 0 inf",
            "P 0 0 0 0",
            "P 0 1e30 0 0",
            "p 0 0 0 1",
            "P0 0 0 1",
        ] {
            assert_eq!(parse_line(line), HelperLine::Other, "{line:?}");
        }
    }

    #[test]
    fn a_status_line_carries_state_device_battery_message() {
        let line = r#"S {"state":"receiving","device":"Nx 1234","battery":80,"message":null}"#;
        assert_eq!(
            parse_line(line),
            HelperLine::Status(HelperStatus {
                state: HelperState::Receiving,
                device: Some("Nx 1234".into()),
                battery: Some(80.0),
                message: None,
            })
        );
        let HelperLine::Status(minimal) = parse_line(r#"S {"state":"scanning"}"#) else {
            panic!("minimal status refused");
        };
        assert_eq!(minimal.state, HelperState::Scanning);
        assert_eq!(minimal.device, None);
    }

    /// The battery is a percentage: anything that is not a number from 0 to
    /// 100 (negative, above 100, beyond an `f32`'s range, a string, null)
    /// reads as unknown, and the rest of the status is kept; `-0` is 0.
    #[test]
    fn a_battery_outside_0_to_100_is_unknown() {
        for (battery, expected) in [
            ("0", Some(0.0)),
            ("100", Some(100.0)),
            ("42.5", Some(42.5)),
            ("-0.0", Some(0.0)),
            ("-1", None),
            ("100.5", None),
            ("1e300", None),
            ("-1e300", None),
            (r#""80""#, None),
            ("null", None),
        ] {
            let line = format!(r#"S {{"state":"receiving","device":"x","battery":{battery}}}"#);
            let HelperLine::Status(status) = parse_line(&line) else {
                panic!("{line:?} refused");
            };
            assert_eq!(status.battery, expected, "{line:?}");
            assert!(status.battery.is_none_or(f32::is_sign_positive), "{line:?}");
            assert_eq!(status.device.as_deref(), Some("x"), "{line:?}");
        }
    }

    /// A device name or a message is read without its surrounding
    /// whitespace, and one that is blank (empty, spaces, tabs, a line
    /// ending) reads as absent, as `null` and a missing key do: every way of
    /// naming no device names none.
    #[test]
    fn a_blank_device_name_or_message_is_absent() {
        for blank in [
            r#""""#,
            r#"" ""#,
            r#""  ""#,
            r#""\t""#,
            r#"" \r\n ""#,
            "null",
        ] {
            let line = format!(r#"S {{"state":"receiving","device":{blank},"message":{blank}}}"#);
            let HelperLine::Status(status) = parse_line(&line) else {
                panic!("{line:?} refused");
            };
            assert_eq!(status.device, None, "{line:?}");
            assert_eq!(status.message, None, "{line:?}");
        }
        let HelperLine::Status(missing) = parse_line(r#"S {"state":"receiving"}"#) else {
            panic!("refused");
        };
        assert_eq!((missing.device, missing.message), (None, None));
        let HelperLine::Status(padded) =
            parse_line(r#"S {"state":"receiving","device":" Nx 1234 ","message":" ok "}"#)
        else {
            panic!("refused");
        };
        assert_eq!(padded.device.as_deref(), Some("Nx 1234"));
        assert_eq!(padded.message.as_deref(), Some("ok"));
    }

    #[test]
    fn bad_or_engine_only_statuses_are_ignored() {
        for line in [
            "S",
            "S {",
            "S []",
            r#"S {"device":"x"}"#,
            r#"S {"state":"dancing"}"#,
            r#"S {"state":"off"}"#,
            r#"S {"state":"missing"}"#,
            r#"S {"state":3}"#,
        ] {
            assert_eq!(parse_line(line), HelperLine::Other, "{line:?}");
        }
    }

    /// A number too large for an `f64` loses its own field only: in the
    /// battery it reads as unknown, in a field the engine does not know it
    /// is skipped, and the state and the other fields are kept.
    #[test]
    fn an_unreadable_number_loses_its_field_only() {
        let HelperLine::Status(status) =
            parse_line(r#"S {"state":"stale","device":"Nx","battery":1e400}"#)
        else {
            panic!("refused");
        };
        assert_eq!(status.state, HelperState::Stale);
        assert_eq!(status.battery, None);
        assert_eq!(status.device.as_deref(), Some("Nx"));
        let HelperLine::Status(status) =
            parse_line(r#"S {"state":"error","later":1e400,"message":"no adapter","battery":50}"#)
        else {
            panic!("refused");
        };
        assert_eq!(status.state, HelperState::Error);
        assert_eq!(status.message.as_deref(), Some("no adapter"));
        assert_eq!(status.battery, Some(50.0));
        // Nested and of any kind, an unknown field is skipped.
        let HelperLine::Status(status) =
            parse_line(r#"S {"extra":{"a":[1e400,"x",null]},"state":"receiving","device":7}"#)
        else {
            panic!("refused");
        };
        assert_eq!(status.state, HelperState::Receiving);
        assert_eq!(status.device, None);
    }

    /// Every state the helper may report reads back as itself.
    #[test]
    fn every_helper_state_reads_back_as_itself() {
        for state in [
            HelperState::Starting,
            HelperState::Scanning,
            HelperState::Connecting,
            HelperState::Waiting,
            HelperState::Receiving,
            HelperState::Stale,
            HelperState::Error,
        ] {
            assert_eq!(HelperState::parse(state.as_str()), Some(state));
        }
    }

    #[test]
    fn other_lines_are_ignored() {
        for line in ["", "omniphony-tracker 0.1.0", "hello", "X 1 2 3"] {
            assert_eq!(parse_line(line), HelperLine::Other);
        }
    }

    #[test]
    fn long_texts_are_cut() {
        let long = "y".repeat(5000);
        let line = format!(r#"S {{"state":"error","message":"{long}"}}"#);
        let HelperLine::Status(status) = parse_line(&line) else {
            panic!("refused");
        };
        assert_eq!(status.message.unwrap().len(), MAX_TEXT_CHARS);
    }
}
