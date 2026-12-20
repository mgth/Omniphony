//! One JSON shape for the kind of a published setting.
//!
//! Two declarations publish a schema: the option registry ([`OptionKind`],
//! `/state/options_schema`) and the plugins' parameters
//! ([`ParamKind`](crate::backend_params::ParamKind), the plugin listings of
//! `available_backends`, `/state/object_generators` and `/state/phantom`).
//! Both describe their kind through [`SchemaKind`], which has one
//! serialization: an object tagged by `type` (`{"type": "float", "min": 0,
//! "max": 1, "step": 0.1}`), the shape the plugin listings have always
//! published. A client reads one kind the same way wherever it comes from.
//!
//! `/state/options_schema` predates it and keeps its own, flat shape (`kind`
//! beside `key`, `values` for an enum's choices): [`SchemaKind::flat_fields`]
//! converts at that edge, so the wire does not change.

use super::OptionKind;

/// The kind of a published setting: what value it takes and within which
/// bounds. Serialized tagged by `type`, snake case.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SchemaKind<'a> {
    /// A bounded number; `step` is a UI hint, not a validation grid.
    Float { min: f32, max: f32, step: f32 },
    /// A bounded integer.
    Int { min: i64, max: i64 },
    /// A switch.
    Bool,
    /// One of a closed set of choices.
    Enum { options: Vec<SchemaChoice<'a>> },
    /// A filesystem path.
    Path,
    /// An editable file resource owned by the renderer.
    File {
        editable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<&'a str>,
        extensions: &'a [&'a str],
    },
    /// Free-form text.
    String,
    /// An integer, or unset (`null`).
    OptionalInt { min: i64, max: i64 },
    /// One of a set the host provides at runtime, named by `source`.
    DynamicEnum { source: &'a str },
    /// `len` bounded numbers set together.
    FloatArray {
        len: usize,
        min: f32,
        max: f32,
        step: f32,
    },
}

/// One choice of a [`SchemaKind::Enum`]: its value, and a label when the
/// declaration gives one (an option's choices are labelled by the client's
/// catalogue instead).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SchemaChoice<'a> {
    pub value: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<&'a str>,
}

impl SchemaKind<'_> {
    /// The kind in the flat shape of `/state/options_schema`: its `kind` name
    /// and the fields set beside it (`values` for an enum's choices, `min`,
    /// `max`, `step`, `len`, `source`), each as that schema has always
    /// spelled it.
    pub fn flat_fields(&self) -> (&'static str, Vec<(&'static str, serde_json::Value)>) {
        match self {
            Self::Float { min, max, step } => (
                "float",
                vec![
                    ("min", (*min).into()),
                    ("max", (*max).into()),
                    ("step", (*step).into()),
                ],
            ),
            Self::Int { min, max } => ("int", vec![("min", (*min).into()), ("max", (*max).into())]),
            Self::Bool => ("bool", Vec::new()),
            Self::Enum { options } => (
                "enum",
                vec![(
                    "values",
                    options
                        .iter()
                        .map(|choice| choice.value)
                        .collect::<Vec<_>>()
                        .into(),
                )],
            ),
            Self::Path => ("path", Vec::new()),
            Self::File { .. } => ("file", Vec::new()),
            Self::String => ("string", Vec::new()),
            Self::OptionalInt { min, max } => (
                "optional_int",
                vec![("min", (*min).into()), ("max", (*max).into())],
            ),
            Self::DynamicEnum { source } => ("dynamic_enum", vec![("source", (*source).into())]),
            Self::FloatArray {
                len,
                min,
                max,
                step,
            } => (
                "float_array",
                vec![
                    ("len", (*len).into()),
                    ("min", (*min).into()),
                    ("max", (*max).into()),
                    ("step", (*step).into()),
                ],
            ),
        }
    }
}

impl OptionKind {
    /// This kind as published ([`SchemaKind`]).
    pub fn schema(self) -> SchemaKind<'static> {
        match self {
            Self::Bool => SchemaKind::Bool,
            Self::Enum(values) => SchemaKind::Enum {
                options: values
                    .iter()
                    .map(|value| SchemaChoice { value, label: None })
                    .collect(),
            },
            Self::Str => SchemaKind::String,
            Self::Float { min, max, step } => SchemaKind::Float { min, max, step },
            Self::DynamicEnum { source } => SchemaKind::DynamicEnum { source },
            Self::OptionalInt { min, max } => SchemaKind::OptionalInt { min, max },
            Self::Int { min, max } => SchemaKind::Int { min, max },
            Self::FloatArray {
                len,
                min,
                max,
                step,
            } => SchemaKind::FloatArray {
                len,
                min,
                max,
                step,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_params::{ParamKind, ParamOption};

    fn tagged(kind: SchemaKind<'_>) -> String {
        serde_json::to_string(&kind).expect("a kind serializes")
    }

    #[test]
    fn an_option_and_a_parameter_of_one_kind_publish_one_shape() {
        let pairs = [
            (
                OptionKind::Float {
                    min: 0.1,
                    max: 3.0,
                    step: 0.01,
                },
                ParamKind::Float {
                    min: 0.1,
                    max: 3.0,
                    step: 0.01,
                },
            ),
            (
                OptionKind::Int { min: 1, max: 65535 },
                ParamKind::Int { min: 1, max: 65535 },
            ),
            (OptionKind::Bool, ParamKind::Bool),
        ];
        for (option, param) in pairs {
            assert_eq!(
                tagged(option.schema()),
                serde_json::to_string(&param).unwrap()
            );
        }
        // An enum's choices: an option's are labelled by the client's
        // catalogue, a parameter's by its declaration.
        assert_eq!(
            tagged(OptionKind::Enum(&["side", "back"]).schema()),
            r#"{"type":"enum","options":[{"value":"side"},{"value":"back"}]}"#
        );
        let param = ParamKind::Enum {
            options: vec![ParamOption {
                value: "side".into(),
                label: "Side".into(),
            }],
        };
        assert_eq!(
            serde_json::to_string(&param).unwrap(),
            tagged(SchemaKind::Enum {
                options: vec![SchemaChoice {
                    value: "side",
                    label: Some("Side"),
                }],
            })
        );
    }

    #[test]
    fn the_kinds_only_options_take_have_a_tagged_shape_too() {
        assert_eq!(tagged(OptionKind::Str.schema()), r#"{"type":"string"}"#);
        assert_eq!(
            tagged(OptionKind::OptionalInt { min: 0, max: 9 }.schema()),
            r#"{"type":"optional_int","min":0,"max":9}"#
        );
        assert_eq!(
            tagged(OptionKind::DynamicEnum { source: "backends" }.schema()),
            r#"{"type":"dynamic_enum","source":"backends"}"#
        );
        assert_eq!(
            tagged(
                OptionKind::FloatArray {
                    len: 2,
                    min: 0.0,
                    max: 4.0,
                    step: 0.01,
                }
                .schema()
            ),
            r#"{"type":"float_array","len":2,"min":0.0,"max":4.0,"step":0.01}"#
        );
    }

    /// `/state/options_schema` keeps its flat shape, converted at the edge:
    /// a kind's name beside the key, `values` for an enum's choices, and its
    /// bounds widened to f64 as that schema has always spelled them.
    #[test]
    fn the_options_schema_keeps_its_flat_shape() {
        let published: std::collections::BTreeMap<String, String> =
            crate::options::schema_entries()
                .into_iter()
                .map(|entry| (entry["key"].as_str().unwrap().to_owned(), entry.to_string()))
                .collect();
        for (key, expected) in [
            (
                "reverb_rt60_s",
                r#"{"default":0.3499999940395355,"flags":[],"helpI18nKey":"help.binaural.rt60","i18nKey":"binaural.rt60","key":"reverb_rt60_s","kind":"float","max":3.0,"min":0.10000000149011612,"step":0.009999999776482582}"#,
            ),
            (
                "output_mode",
                r#"{"default":"speaker","flags":[],"helpI18nKey":"help.outputMode","i18nKey":"outputMode.selectTitle","key":"output_mode","kind":"enum","values":["speaker","binaural"]}"#,
            ),
            (
                "head_tracking_sony_port",
                r#"{"default":4243,"flags":[],"group":{"effect":"none","i18nKey":"binaural.headTrackingTitle","key":"head_tracking","mode":"live"},"helpI18nKey":"help.binaural.trackSonyPort","i18nKey":"binaural.trackSonyPortLabel","key":"head_tracking_sony_port","kind":"int","max":65535,"min":1}"#,
            ),
            (
                "binaural_ear_gains",
                r#"{"default":[1.0,1.0],"flags":[],"i18nKey":"binaural.earGains","key":"binaural_ear_gains","kind":"float_array","len":2,"max":4.0,"min":0.0,"step":0.009999999776482582}"#,
            ),
            (
                "render_backend",
                r#"{"default":"vbap","flags":[],"group":{"effect":"topology","i18nKey":"backend.title","key":"backend","mode":"live"},"i18nKey":"backend.title","key":"render_backend","kind":"dynamic_enum","source":"backends"}"#,
            ),
            (
                "object_generator_id",
                r#"{"default":"","flags":["replan"],"helpI18nKey":"help.objectGenerator","i18nKey":"twoDSources.objectGeneratorLabel","key":"object_generator_id","kind":"string"}"#,
            ),
        ] {
            assert_eq!(published[key], expected, "{key}");
        }
    }
}
