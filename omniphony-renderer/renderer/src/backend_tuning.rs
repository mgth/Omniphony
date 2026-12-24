//! One declaration per built-in backend parameter.
//!
//! [`backend_tuning!`] takes a struct whose fields are a backend's parameters,
//! each with its default, its label, its control and its help, and generates
//! the three things that used to be written apart and could drift:
//!
//! - the typed struct the model is built from, and its `Default`;
//! - `specs()`, the published schema
//!   ([`ParamSpec`](crate::backend_params::ParamSpec)), keyed by field name;
//! - `from_bag()`, which reads the stored values, field by field, when the
//!   backend is built.
//!
//! How a stored value is read belongs to the control ([`TuningValue`]). The
//! bounds a control publishes are what the UI offers; whether they also bind a
//! stored value is part of its declaration, because the parameters differ: see
//! [`FloatRange`] and [`CountRange`]. `tests/backend_params.rs` records what
//! every parameter publishes and resolves to.

use crate::backend_params::{ParamKind, ParamOption, ParamValue};

/// A type a declared parameter can have.
pub(crate) trait TuningValue: Copy {
    /// The control declared beside the field: what the UI offers, and how a
    /// stored value is read.
    type Control;

    fn kind(control: &Self::Control) -> ParamKind;

    /// This value as the bag stores it.
    fn to_param(self) -> ParamValue;

    /// The parameter a stored value gives, `None` to leave it unset.
    fn from_param(control: &Self::Control, stored: &ParamValue) -> Option<Self>;
}

/// The control of an `f32`: inclusive bounds and a step.
pub(crate) struct FloatRange {
    min: f32,
    max: f32,
    step: f32,
    clamped: bool,
}

impl FloatRange {
    /// A stored value is brought within the bounds, and one that is not
    /// finite is no value.
    pub(crate) const fn clamped(min: f32, max: f32, step: f32) -> Self {
        Self {
            min,
            max,
            step,
            clamped: true,
        }
    }

    /// The bounds are the UI's only: a stored number is taken as it stands,
    /// out of them or not finite, and reaches the model unchecked.
    pub(crate) const fn as_stored(min: f32, max: f32, step: f32) -> Self {
        Self {
            min,
            max,
            step,
            clamped: false,
        }
    }
}

impl TuningValue for f32 {
    type Control = FloatRange;

    fn kind(control: &FloatRange) -> ParamKind {
        ParamKind::Float {
            min: control.min,
            max: control.max,
            step: control.step,
        }
    }

    fn to_param(self) -> ParamValue {
        ParamValue::Float(self)
    }

    fn from_param(control: &FloatRange, stored: &ParamValue) -> Option<Self> {
        let value = stored.as_f32()?;
        if !control.clamped {
            return Some(value);
        }
        value
            .is_finite()
            .then(|| value.clamp(control.min, control.max))
    }
}

/// The control of a `usize`: inclusive bounds. The lower one binds a stored
/// value; the upper one is the UI's only.
pub(crate) struct CountRange {
    pub(crate) min: u32,
    pub(crate) max: u32,
}

impl TuningValue for usize {
    type Control = CountRange;

    fn kind(control: &CountRange) -> ParamKind {
        ParamKind::Int {
            min: control.min.into(),
            max: control.max.into(),
        }
    }

    fn to_param(self) -> ParamValue {
        ParamValue::Int(self as i64)
    }

    fn from_param(control: &CountRange, stored: &ParamValue) -> Option<Self> {
        stored
            .as_i64()
            .map(|value| value.max(control.min.into()) as usize)
    }
}

/// The control of a `bool`. Only a stored bool is one.
pub(crate) struct Switch;

impl TuningValue for bool {
    type Control = Switch;

    fn kind(_: &Switch) -> ParamKind {
        ParamKind::Bool
    }

    fn to_param(self) -> ParamValue {
        ParamValue::Bool(self)
    }

    fn from_param(_: &Switch, stored: &ParamValue) -> Option<Self> {
        stored.as_bool()
    }
}

/// The control of an enum: its choices in the order they are offered, each
/// with its label.
pub(crate) struct Choices<T: 'static>(pub(crate) &'static [(T, &'static str)]);

impl<T: TuningValue> Choices<T> {
    pub(crate) fn kind(&self) -> ParamKind {
        ParamKind::Enum {
            options: self
                .0
                .iter()
                .map(|(choice, label)| ParamOption {
                    value: choice.to_param().as_str().unwrap_or_default().to_string(),
                    label: label.to_string(),
                })
                .collect(),
        }
    }
}

/// [`TuningValue`] for an enum: stored in its canonical spelling (`as_str`),
/// read by `$parse` (`fn(&str) -> Option<_>`), a spelling it refuses being no
/// value.
macro_rules! tuning_choice {
    ($ty:ty, $parse:expr) => {
        impl $crate::backend_tuning::TuningValue for $ty {
            type Control = $crate::backend_tuning::Choices<$ty>;

            fn kind(control: &Self::Control) -> $crate::backend_params::ParamKind {
                control.kind()
            }

            fn to_param(self) -> $crate::backend_params::ParamValue {
                $crate::backend_params::ParamValue::Text(self.as_str().to_string())
            }

            fn from_param(
                _: &Self::Control,
                stored: &$crate::backend_params::ParamValue,
            ) -> Option<Self> {
                stored.as_str().and_then($parse)
            }
        }
    };
}
pub(crate) use tuning_choice;

/// Declare a backend's parameters (see the module docs):
///
/// ```ignore
/// backend_tuning! {
///     /// What the struct is.
///     #[derive(Debug, Clone, Copy)]
///     pub struct MyTuning {
///         /// What the model does with it.
///         pub sharpness: f32 = 2.0,
///             "Sharpness", FloatRange::clamped(0.5, 8.0, 0.1),
///             requires: "supports_realtime", // optional
///             help: "What the user reads.";
///     }
/// }
/// ```
macro_rules! backend_tuning {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {$(
            $(#[$field_meta:meta])*
            $field_vis:vis $field:ident: $ty:ty = $default:expr,
                $label:literal, $control:expr,
                $(requires: $requires:literal,)?
                help: $help:literal;
        )+}
    ) => {
        $(#[$meta])*
        $vis struct $name {$(
            $(#[$field_meta])*
            $field_vis $field: $ty,
        )+}

        impl Default for $name {
            fn default() -> Self {
                Self {$(
                    $field: $default,
                )+}
            }
        }

        impl $name {
            /// The parameters as published, in declaration order.
            pub(crate) fn specs() -> Vec<$crate::backend_params::ParamSpec> {
                use $crate::backend_tuning::TuningValue;
                let defaults = Self::default();
                vec![$(
                    $crate::backend_params::ParamSpec {
                        key: stringify!($field),
                        label: $label,
                        i18n_key: None,
                        unit: None,
                        kind: <$ty as TuningValue>::kind(&$control),
                        default: defaults.$field.to_param(),
                        requires: None$(.or(Some($requires)))?,
                        help: Some($help),
                    },
                )+]
            }

            /// The values a backend's bag entry holds, each one it lacks or
            /// that cannot be read being `unset`'s. Read when the backend is
            /// built, never on the audio path.
            pub(crate) fn from_bag(
                bag: Option<&$crate::plugin::ParamMap>,
                unset: Self,
            ) -> Self {
                use $crate::backend_tuning::TuningValue;
                Self {$(
                    $field: bag
                        .and_then(|bag| bag.get(stringify!($field)))
                        .and_then(|stored| <$ty as TuningValue>::from_param(&$control, stored))
                        .unwrap_or(unset.$field),
                )+}
            }
        }
    };
}
pub(crate) use backend_tuning;
