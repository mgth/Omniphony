//! Options declared once.
//!
//! A row of [`declared_options!`] is the whole declaration of an option: its
//! value type and default, its kind and labels. The macro generates from it
//!
//! * the field of [`DeclaredOptions`] that holds the live value
//!   (`LiveParams::options`), and its default;
//! * the field of [`DeclaredOptionsConfig`] that holds the saved value
//!   (`RenderConfig::options`, flattened: the key is the option's key);
//! * the constant in [`defaults`] (what a CLI default or a test refers to);
//! * the [`OptionSpec`] row, whose `set` / `get_json` / `config_store` /
//!   `config_seed` follow from the value type ([`DeclaredValue`]).
//!
//! So adding a live option that fits here is one row plus the code that uses
//! the value. A row may replace any of the four functions when it needs to
//! (a legacy wire shape, a value always written).
//!
//! An option whose live value sits inside a larger structure (the binaural
//! stage, the room, the evaluation layer, the hybrid backend) and whose saved
//! value sits in a config field or section is declared by a row of the
//! macro's `@nested` form instead: the row names those paths, and the macro
//! generates its [`OptionSpec`] alone (the field, its default and the section
//! are the structure's), as a constant of a `nested` module that
//! `NESTED_ROWS` lists in the row's place.

use super::{
    BACKEND, BACKENDS, BRIR, BRIR_MAX_LENGTH_KIND, BRIR_ROOM_LEVEL_KIND, BRIR_TAIL_FLOOR_KIND,
    DISTANCE_DIFFUSE, DISTANCE_DIFFUSE_CURVE_KIND, DISTANCE_DIFFUSE_THRESHOLD_KIND,
    DISTANCE_METRICS, DISTANCE_MODEL, DISTANCE_MODELS, EAR_GAINS_KIND, EVALUATION,
    EVALUATION_MODES, GRID_CELLS_KIND, GRID_CELLS_OR_NONE_KIND, HEAD_RADIUS_KIND, HEAD_TRACKING,
    HRIR_SOURCE, HYBRID_CURVE_SMOOTHING_KIND, LegacyAddr, MASTER_GAIN_KIND, MIRROR_AXES,
    NEGATIVE_Z, OBJECT_SIZE_INTERVALS_KIND, OptionDefault, OptionEnv, OptionFlags, OptionKind,
    OptionSpec, POLAR_DISTANCE_MAX_KIND, PREDELAY_KIND, REFLECTION_ROOM_KIND, REVERB_SIZE_KIND,
    ROOM, ROOM_CENTER_BLEND_KIND, ROOM_EXTENT_KIND, ROOM_RATIO_KIND, RT60_KIND, RT60_RATIO_KIND,
    RawOptionValue, SONY_PORT_KIND, TRACKING_SMOOTHING_KIND, UNIT_LEVEL_KIND, UNIT_SCALE_KIND,
    WALL_CUTOFF_KIND, binaural_cfg, binaural_cfg_mut, bool_canonical, brir_tracking_text, clamp_to,
    configured_hybrid_leg, configured_polar_grid, configured_room, ear_gains, grid_is_forced,
    head_tracking_cfg, head_tracking_cfg_mut, hrir_selector, hrir_source_text, non_negative,
    positive, raw_bool, raw_float, raw_float_if, raw_floats, raw_int, raw_str, reflections_cfg,
    reflections_cfg_mut, remember_hrir_file, resolve_backend, resolve_hybrid_leg, reverb_cfg,
    reverb_cfg_mut, round6, seeded_grid, set_ear_gains, set_tracking_address, tracking_address,
};
use crate::binaural::{DEFAULT_SONY_PORT, HeadTrackingFormat, HeadTrackingSource, HrirSource};
use crate::config::RenderConfig;
use crate::config::unknown_values::{EnumKey, keep_unknown};
use crate::dsp::db::{db_to_linear, linear_to_db};
use crate::evaluation_grid::{EVALUATION_GRID_SOURCES, EvaluationGrid, EvaluationGridSource};
use crate::live_params::{
    BinauralMode, CrossoverType, HrirUpdateLattice, LiveEvaluationMode, LiveParams,
    OutputChannelMapping, OutputMode, PhantomExtractMode, RampMode, SurroundPlacement,
    is_settable_gain,
};
use crate::spatial_vbap::{DistanceMetric, DistanceModel, MirrorAxes};
use omniphony_osc_contract as osc_contract;

/// How a value type declared here behaves on each layer.
pub trait DeclaredValue: Clone + Sized {
    /// The type of its declared default (`&'static str` for a `String`).
    type Default: Copy;
    fn from_default(default: Self::Default) -> Self;
    fn is_default(&self, default: Self::Default) -> bool;
    /// A client value, validated (and bounded) for `kind`.
    fn from_raw(raw: &RawOptionValue, kind: OptionKind) -> Option<Self>;
    /// The value applied, as echoed in logs.
    fn canonical(&self) -> String;
    fn to_json(&self) -> serde_json::Value;
    /// The value written to the config.
    fn stored(&self) -> Self {
        self.clone()
    }
    /// A value read from the config, bounded like a client write.
    fn bounded(self, _kind: OptionKind) -> Self {
        self
    }
    /// A config value as a flat row seeds it: bounded, an infinity to the
    /// bound it is past, or `None` (the live value kept) for no number.
    fn clamped(self, kind: OptionKind) -> Option<Self> {
        Some(self.bounded(kind))
    }
    /// A client value for a nested row: as [`from_raw`](Self::from_raw),
    /// refused unless a float passes the row's `accept` predicate before it
    /// is bounded ([`raw_float_if`]). Other types have no predicate.
    fn from_raw_if(
        raw: &RawOptionValue,
        kind: OptionKind,
        _accept: fn(f32) -> bool,
    ) -> Option<Self> {
        Self::from_raw(raw, kind)
    }
    /// A config value as a nested row seeds it: bounded like a client write,
    /// or `None` (the live value kept) when a float is not finite or fails
    /// the row's `accept` predicate.
    fn seeded(self, kind: OptionKind, _accept: fn(f32) -> bool) -> Option<Self> {
        Some(self.bounded(kind))
    }
}

impl DeclaredValue for bool {
    type Default = bool;
    fn from_default(default: bool) -> Self {
        default
    }
    fn is_default(&self, default: bool) -> bool {
        *self == default
    }
    fn from_raw(raw: &RawOptionValue, _kind: OptionKind) -> Option<Self> {
        raw_bool(raw)
    }
    fn canonical(&self) -> String {
        bool_canonical(*self)
    }
    fn to_json(&self) -> serde_json::Value {
        (*self).into()
    }
}

/// Saved to six decimals; a value within 1e-4 of the default is the default.
impl DeclaredValue for f32 {
    type Default = f32;
    fn from_default(default: f32) -> Self {
        default
    }
    fn is_default(&self, default: f32) -> bool {
        (*self - default).abs() <= 1e-4
    }
    fn from_raw(raw: &RawOptionValue, kind: OptionKind) -> Option<Self> {
        raw_float(raw, kind)
    }
    fn canonical(&self) -> String {
        format!("{self}")
    }
    fn to_json(&self) -> serde_json::Value {
        (*self).into()
    }
    fn stored(&self) -> Self {
        round6(*self)
    }
    fn bounded(self, kind: OptionKind) -> Self {
        clamp_to(kind, self)
    }
    /// A clamp keeps a NaN.
    fn clamped(self, kind: OptionKind) -> Option<Self> {
        (!self.is_nan()).then(|| self.bounded(kind))
    }
    fn from_raw_if(
        raw: &RawOptionValue,
        kind: OptionKind,
        accept: fn(f32) -> bool,
    ) -> Option<Self> {
        raw_float_if(raw, kind, accept)
    }
    fn seeded(self, kind: OptionKind, accept: fn(f32) -> bool) -> Option<Self> {
        (self.is_finite() && accept(self)).then(|| clamp_to(kind, self))
    }
}

/// A fixed number of floats set together (the room's width, length and
/// height): each bounded like a [`f32`], saved to six decimals; within 1e-4
/// of the default on every axis is the default.
impl<const N: usize> DeclaredValue for [f32; N] {
    type Default = [f32; N];
    fn from_default(default: [f32; N]) -> Self {
        default
    }
    fn is_default(&self, default: [f32; N]) -> bool {
        self.iter()
            .zip(default)
            .all(|(value, default)| value.is_default(default))
    }
    fn from_raw(raw: &RawOptionValue, kind: OptionKind) -> Option<Self> {
        raw_floats::<N>(raw, kind)
    }
    fn canonical(&self) -> String {
        self.map(|value| value.canonical()).join(",")
    }
    fn to_json(&self) -> serde_json::Value {
        self.as_slice().into()
    }
    fn stored(&self) -> Self {
        self.map(round6)
    }
    fn bounded(self, kind: OptionKind) -> Self {
        self.map(|value| clamp_to(kind, value))
    }
    fn clamped(self, kind: OptionKind) -> Option<Self> {
        (!self.iter().any(|value| value.is_nan())).then(|| self.bounded(kind))
    }
    fn seeded(self, kind: OptionKind, _accept: fn(f32) -> bool) -> Option<Self> {
        self.iter()
            .all(|value| value.is_finite())
            .then(|| self.bounded(kind))
    }
}

impl DeclaredValue for usize {
    type Default = usize;
    fn from_default(default: usize) -> Self {
        default
    }
    fn is_default(&self, default: usize) -> bool {
        *self == default
    }
    fn from_raw(raw: &RawOptionValue, kind: OptionKind) -> Option<Self> {
        usize::try_from(raw_int(raw, kind)?).ok()
    }
    fn canonical(&self) -> String {
        self.to_string()
    }
    fn to_json(&self) -> serde_json::Value {
        (*self).into()
    }
    /// A value past `i64` is past every kind's greatest.
    fn bounded(self, kind: OptionKind) -> Self {
        match kind {
            OptionKind::Int { min, max } => {
                let value = i64::try_from(self).unwrap_or(i64::MAX).clamp(min, max);
                usize::try_from(value).unwrap_or(0)
            }
            _ => self,
        }
    }
}

/// [`DeclaredValue`] for an integer type narrower than `i64`.
macro_rules! narrow_int_value {
    ($($ty:ty),* $(,)?) => {$(
        impl DeclaredValue for $ty {
            type Default = $ty;
            fn from_default(default: $ty) -> Self {
                default
            }
            fn is_default(&self, default: $ty) -> bool {
                *self == default
            }
            fn from_raw(raw: &RawOptionValue, kind: OptionKind) -> Option<Self> {
                <$ty>::try_from(raw_int(raw, kind)?).ok()
            }
            fn canonical(&self) -> String {
                self.to_string()
            }
            fn to_json(&self) -> serde_json::Value {
                (*self).into()
            }
            fn bounded(self, kind: OptionKind) -> Self {
                match kind {
                    OptionKind::Int { min, max } => {
                        <$ty>::try_from(i64::from(self).clamp(min, max)).unwrap_or(self)
                    }
                    _ => self,
                }
            }
        }
    )*};
}

narrow_int_value!(i32, u16);

impl DeclaredValue for String {
    type Default = &'static str;
    fn from_default(default: &'static str) -> Self {
        default.to_owned()
    }
    fn is_default(&self, default: &'static str) -> bool {
        self == default
    }
    fn from_raw(raw: &RawOptionValue, _kind: OptionKind) -> Option<Self> {
        raw_str(raw).map(str::to_owned)
    }
    fn canonical(&self) -> String {
        self.clone()
    }
    fn to_json(&self) -> serde_json::Value {
        self.as_str().into()
    }
}

/// An enum read from its canonical spelling or an alias (`from_str`), and
/// written in its canonical spelling (`as_str`, which its serde derive
/// agrees with). A config value it does not know is kept, not refused
/// (`config::unknown_values`).
pub trait DeclaredEnum: Copy + PartialEq + serde::Serialize + 'static {
    fn as_str(self) -> &'static str;
    fn from_str(value: &str) -> Option<Self>;
}

/// [`DeclaredValue`] for an enum: read by `$parse` (`fn(&str) -> Option<_>`),
/// published in its canonical spelling (`as_str`).
macro_rules! enum_value {
    ($ty:ty, $parse:expr) => {
        impl DeclaredValue for $ty {
            type Default = $ty;
            fn from_default(default: $ty) -> Self {
                default
            }
            fn is_default(&self, default: $ty) -> bool {
                *self == default
            }
            fn from_raw(raw: &RawOptionValue, _kind: OptionKind) -> Option<Self> {
                ($parse)(raw_str(raw)?)
            }
            fn canonical(&self) -> String {
                self.as_str().to_owned()
            }
            fn to_json(&self) -> serde_json::Value {
                self.as_str().into()
            }
        }
    };
}

macro_rules! declared_enum {
    ($($ty:ty),* $(,)?) => {$(
        impl DeclaredEnum for $ty {
            fn as_str(self) -> &'static str {
                <$ty>::as_str(self)
            }
            fn from_str(value: &str) -> Option<Self> {
                <$ty>::from_str(value)
            }
        }

        enum_value!($ty, <$ty>::from_str);
    )*};
}

declared_enum!(
    SurroundPlacement,
    OutputChannelMapping,
    PhantomExtractMode,
    CrossoverType,
    RampMode,
);

/// How a nested row's value is held by its config field: as itself, an enum
/// as its canonical spelling in a `String` field, or a port in an `i64` one,
/// which takes a number out of its range.
trait SavedAs<Saved>: Sized {
    fn to_saved(&self) -> Saved;
    /// The value a saved one names; `None` for a string the type refuses,
    /// which leaves the live value alone.
    fn from_saved(saved: Saved) -> Option<Self>;
}

impl<T: DeclaredValue> SavedAs<T> for T {
    fn to_saved(&self) -> T {
        self.clone()
    }
    fn from_saved(saved: T) -> Option<T> {
        Some(saved)
    }
}

/// A port saved in an `i64`, so that one out of range does not fail the file:
/// it is brought into a port's, then into the row's kind.
impl SavedAs<i64> for u16 {
    fn to_saved(&self) -> i64 {
        i64::from(*self)
    }
    fn from_saved(saved: i64) -> Option<Self> {
        u16::try_from(saved.clamp(0, i64::from(u16::MAX))).ok()
    }
}

/// An enum of a nested row whose config field is a `String`.
macro_rules! text_enum {
    ($($ty:ty: $parse:expr),* $(,)?) => {$(
        enum_value!($ty, $parse);

        impl SavedAs<String> for $ty {
            fn to_saved(&self) -> String {
                self.as_str().to_owned()
            }
            fn from_saved(saved: String) -> Option<Self> {
                ($parse)(saved.as_str())
            }
        }
    )*};
}

text_enum!(
    OutputMode: OutputMode::from_str,
    BinauralMode: BinauralMode::from_str,
    HrirUpdateLattice: HrirUpdateLattice::from_str,
    DistanceModel: parsed,
    DistanceMetric: parsed,
    MirrorAxes: parsed,
    EvaluationGridSource: EvaluationGridSource::parse,
    LiveEvaluationMode: LiveEvaluationMode::from_str,
    HeadTrackingFormat: HeadTrackingFormat::from_str,
    HeadTrackingSource: HeadTrackingSource::parse,
);

/// A string read by the type's own `FromStr`, aliases included.
fn parsed<T: std::str::FromStr>(value: &str) -> Option<T> {
    value.parse().ok()
}

/// A value of an evaluation grid: of the grid a bridge hints (`save: grid`),
/// a field of the live evaluation layer that [`EvaluationGrid`] holds under
/// the same path, or of the polar grid (`save: polar`).
trait GridValue: DeclaredValue + Copy {
    /// Brought within its kind (a grid has a cell at least).
    fn within(self, kind: OptionKind) -> Self {
        self.bounded(kind)
    }
    /// The value a save writes while the grid is forced; `None` keeps the key
    /// out of the file.
    fn forced(self, kind: OptionKind) -> Option<Self> {
        Some(self.within(kind))
    }
}

impl GridValue for bool {}
impl GridValue for usize {}
impl GridValue for i32 {}

impl GridValue for f32 {
    /// No number is the kind's least.
    fn within(self, kind: OptionKind) -> Self {
        match kind {
            OptionKind::Float { min, .. } if self.is_nan() => min,
            _ => self.bounded(kind),
        }
    }
}

impl GridValue for LiveEvaluationMode {
    /// A forced grid has a concrete mode: `auto` is not written.
    fn forced(self, _kind: OptionKind) -> Option<Self> {
        (self != Self::Auto).then_some(self)
    }
}

/// `seeded`, what a row made of the value `saved` in the file; noted for the
/// log when that is not the value itself ([`OptionEnv::note`]).
fn noted<T: DeclaredValue>(
    env: &OptionEnv,
    key: &'static str,
    saved: &T,
    seeded: Option<T>,
) -> Option<T> {
    let saved = saved.canonical();
    if seeded.as_ref().map(T::canonical).as_ref() != Some(&saved) {
        env.note(key, saved);
    }
    seeded
}

/// Reads an enum-typed config value through [`DeclaredEnum::from_str`]; a
/// value it refuses is kept for the section's `extra` ([`keep_unknown`]).
struct KeptEnum<T>(&'static str, std::marker::PhantomData<T>);

impl<'de, T: DeclaredEnum> serde::de::DeserializeSeed<'de> for KeptEnum<T> {
    type Value = Option<T>;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        keep_unknown(deserializer, None, self.0, "render.", |value| {
            use serde::de::Error;
            match &value {
                serde_yaml_ng::Value::Null => Ok(None),
                serde_yaml_ng::Value::String(s) => T::from_str(s)
                    .map(Some)
                    .ok_or_else(|| serde_yaml_ng::Error::custom(format!("unknown value `{s}`"))),
                _ => Err(serde_yaml_ng::Error::custom("expected a string")),
            }
        })
    }
}

/// The Rust type of a declared row's value, by category.
macro_rules! declared_ty {
    (Bool) => {
        bool
    };
    (Float) => {
        f32
    };
    (Int) => {
        usize
    };
    (Int($ty:ty)) => {
        $ty
    };
    (Str) => {
        String
    };
    (Enum($ty:ty)) => {
        $ty
    };
    (FloatArray($ty:ty)) => {
        $ty
    };
}

/// A declared row's published default, by category (a const: the row is).
macro_rules! declared_default {
    (Bool, $value:expr) => {
        OptionDefault::Bool($value)
    };
    (Float, $value:expr) => {
        OptionDefault::Float($value)
    };
    (Int, $value:expr) => {
        OptionDefault::Int($value as i64)
    };
    (Int($ty:ty), $value:expr) => {
        OptionDefault::Int($value as i64)
    };
    (Str, $value:expr) => {
        OptionDefault::Str($value)
    };
    (Enum($ty:ty), $value:expr) => {
        OptionDefault::Str(<$ty>::as_str($value))
    };
    (FloatArray($ty:ty), $value:expr) => {
        OptionDefault::FloatArray(&$value)
    };
}

/// A nested row's published default: `Build` for a row that declares none.
macro_rules! nested_default {
    ($cat:ident $(($ety:ty))? ;) => {
        OptionDefault::Build
    };
    ($cat:ident $(($ety:ty))? ; $value:expr) => {
        declared_default!($cat $(($ety))?, $value)
    };
}

/// A nested row's constant in `nested_defaults`; none for a row that declares
/// no default.
macro_rules! nested_default_const {
    ($name:ident: $cat:ident $(($ety:ty))? ;) => {};
    ($name:ident: $cat:ident $(($ety:ty))? ; $value:expr) => {
        pub const $name: <declared_ty!($cat $(($ety))?) as DeclaredValue>::Default = $value;
    };
}

/// How a declared row's config value is read, by category.
macro_rules! declared_seed {
    (Enum($ty:ty), $key:expr) => {
        KeptEnum::<$ty>($key, std::marker::PhantomData)
    };
    ($cat:ident, $key:expr) => {
        std::marker::PhantomData::<Option<declared_ty!($cat)>>
    };
}

/// The [`EnumKey`] of an enum row (`None` for any other category).
macro_rules! declared_enum_key {
    (Enum($ty:ty), $name:ident) => {
        Some(EnumKey {
            parent: None,
            key: stringify!($name),
            chosen: |render: &RenderConfig| {
                render
                    .options
                    .$name
                    .as_ref()
                    .is_some_and(|value| !value.is_default(defaults::$name))
            },
            clear: |render: &mut RenderConfig| render.options.$name = None,
        })
    };
    ($cat:ident, $name:ident) => {
        None
    };
}

/// `$given` when the row supplies it, `$fallback` otherwise.
macro_rules! given_or {
    ($given:expr ; $fallback:expr) => {
        $given
    };
    (; $fallback:expr) => {
        $fallback
    };
}

/// A nested row's `accept` predicate: given on a `Float` row only, every
/// value accepted when absent.
macro_rules! nested_accept {
    (Float ; $accept:expr) => {
        $accept
    };
    ($cat:ident $(($ety:ty))? ; $accept:expr) => {
        compile_error!("`accept:` applies to a Float row")
    };
    ($cat:ident $(($ety:ty))? ;) => {
        (|_: f32| true) as fn(f32) -> bool
    };
}

/// A nested row's saved value (`Option<_>`), read from a field of the config
/// (`(field)`) or of a section (`(section / section_mut . field)`: `section`
/// reads it as an `Option<&_>`, `section_mut` creates it when absent).
macro_rules! nested_saved {
    ($render:ident ; $field:ident) => {
        $render.$field.clone()
    };
    ($render:ident ; $section:ident / $section_mut:ident . $field:ident) => {
        $section($render).and_then(|section| section.$field.clone())
    };
}

/// A nested row's live value: the field at a path of `LiveParams`
/// (`live . a . b`), one element of an array there (`live . (a . b[0])`), or
/// a value read by a function and written by another
/// (`live . (read / write)`), for one that is no single field. A `save: joint`
/// row with its own `set:` too may name the function that reads it alone
/// (`live . (read)`): the text it publishes is then not all it saves.
macro_rules! nested_live {
    ($live:ident . ($read:ident)) => {
        $read($live)
    };
    ($live:ident . ($($field:ident).+ [$index:literal])) => {
        $live.$($field).+[$index]
    };
    ($live:ident . ($read:ident / $write:ident)) => {
        $read($live)
    };
    ($live:ident . $($field:ident).+) => {
        $live.$($field).+
    };
}

/// Write a nested row's live value (see [`nested_live!`]).
macro_rules! nested_live_set {
    ($live:ident . ($read:ident), $value:expr) => {
        compile_error!("a row that only names what reads it gives its own `set:` and `seed:`")
    };
    ($live:ident . ($($field:ident).+ [$index:literal]), $value:expr) => {
        $live.$($field).+[$index] = $value
    };
    ($live:ident . ($read:ident / $write:ident), $value:expr) => {
        $write($live, $value)
    };
    ($live:ident . $($field:ident).+, $value:expr) => {
        $live.$($field).+ = $value
    };
}

/// Seed a nested row's live value, within its kind whatever the file holds
/// and noted for the log when the kind changes it: from its saved value alone
/// (`$saved`, bounded by `$bounded`), or for a `grid` row from the grid the
/// config says ([`seeded_grid`]), and only when it says none from the row's
/// own saved value: otherwise the live one stays. A `polar` row is seeded even
/// from an empty section, from the polar grid laid out for the config
/// ([`configured_polar_grid`]); an infinite one keeps the live value. A
/// compile error for a `joint` row, which must give its own seed.
macro_rules! nested_seed {
    (joint $($rest:tt)*) => {
        compile_error!("a `save: joint` row gives its own `store:` and `seed:`")
    };
    (grid $key:expr ; $live:ident . evaluation . $($field:ident).+ ; $kind:expr, $render:ident, $env:ident ; $saved:expr ; $bounded:expr) => {
        let grid: Option<EvaluationGrid> = seeded_grid($live, $render, $env);
        let saved = $saved;
        // A forced grid already has the key's value brought within its kind.
        if let Some(saved) = saved.filter(|_| grid_is_forced($live)) {
            noted($env, $key, &saved, Some(GridValue::within(saved, $kind)));
        }
        let value = match grid {
            Some(grid) => Some(grid.$($field).+),
            None => saved,
        };
        if let Some(value) =
            value.and_then(|value| noted($env, $key, &value, Some(GridValue::within(value, $kind))))
        {
            $live.evaluation.$($field).+ = value;
        }
    };
    (grid $($rest:tt)*) => {
        compile_error!("a `save: grid` row's value is a field of `evaluation`")
    };
    (polar $key:expr ; $live:ident . evaluation . polar . $field:ident ; $kind:expr, $render:ident, $env:ident ; $saved:expr ; $bounded:expr) => {
        // The key's own value is what is noted: laying the grid out moves a
        // sound one onto whole steps, and reads the other keys.
        if let Some(saved) = $saved {
            noted($env, $key, &saved, Some(GridValue::within(saved, $kind)));
        }
        let value = configured_polar_grid($render, $live).$field;
        $live.evaluation.polar.$field = GridValue::within(value, $kind);
    };
    (polar $($rest:tt)*) => {
        compile_error!("a `save: polar` row's value is a field of `evaluation.polar`")
    };
    ($save:ident $key:expr ; $live:ident . $first:tt $(. $field:ident)* ; $kind:expr, $render:ident, $env:ident ; $saved:expr ; $bounded:expr) => {
        if let Some(value) = $saved.and_then(|value| {
            let seeded = $bounded(value.clone());
            noted($env, $key, &value, seeded)
        }) {
            nested_live_set!($live . $first $(. $field)*, value);
        }
    };
}

/// Write a nested row's value into the config. `always`: the live value as
/// it is, its section created when absent (the binaural sections' rows).
/// `unless_default`: as a flat declared row, rounded, absent at the default;
/// an absent section is not created to hold nothing.
/// `unless_default_in_section`: the same, but the section is created whatever
/// the value, as `always` creates it (a field of a section only).
/// `unless_default_unrounded`: the same without the rounding, for a float
/// always saved as it is (a field of the config only). `joint`: the row gives
/// its own `store:` and `seed:`, because it is saved or seeded with other
/// rows as a whole (the room), or in another unit (the master gain, in
/// decibels), or with a state of its own (the tracker source, of which the
/// file may hold an unknown one; the HRIR source, with the files it names),
/// or in another shape (the BRIR head tracking, a boolean absent for `auto`);
/// nothing is generated from its `config:`, which only names the key that
/// holds it (the room's, in the ratio form of the file).
/// `grid`: a value of the evaluation grid (a field of the config only),
/// written while the grid is forced and absent while it follows the bridge
/// ([`grid_is_forced`]); a renderer that never settled its grid against a
/// bridge (the standby runtime) keeps the key as the file has it. `polar`: a
/// value of the polar grid (a field of the config only), brought within its
/// kind, then absent at the default and saved unrounded.
macro_rules! nested_store {
    (joint, $render:ident, $value:expr, $default:expr, $context:tt ; $($config:tt)+) => {
        compile_error!("a `save: joint` row gives its own `store:` and `seed:`")
    };
    (grid, $render:ident, $value:expr, $default:expr, ($live:ident, $env:ident, $kind:expr) ; $field:ident) => {
        if $env.grid_settled() {
            $render.$field = grid_is_forced($live)
                .then(|| GridValue::forced(*$value, $kind))
                .flatten()
                .map(|value| SavedAs::to_saved(&value));
        }
    };
    (polar, $render:ident, $value:expr, $default:expr, ($live:ident, $env:ident, $kind:expr) ; $field:ident) => {
        let value = GridValue::within(*$value, $kind);
        $render.$field = (!value.is_default($default)).then(|| SavedAs::to_saved(&value));
    };
    (always, $render:ident, $value:expr, $default:expr, $context:tt ; $field:ident) => {
        $render.$field = Some(SavedAs::to_saved($value))
    };
    (always, $render:ident, $value:expr, $default:expr, $context:tt ; $section:ident / $section_mut:ident . $field:ident) => {
        $section_mut($render).$field = Some(SavedAs::to_saved($value))
    };
    (unless_default, $render:ident, $value:expr, $default:expr, $context:tt ; $field:ident) => {
        $render.$field = (!$value.is_default($default)).then(|| SavedAs::to_saved(&$value.stored()))
    };
    (unless_default_unrounded, $render:ident, $value:expr, $default:expr, $context:tt ; $field:ident) => {
        $render.$field = (!$value.is_default($default)).then(|| SavedAs::to_saved($value))
    };
    (unless_default, $render:ident, $value:expr, $default:expr, $context:tt ; $section:ident / $section_mut:ident . $field:ident) => {
        if !$value.is_default($default) {
            $section_mut($render).$field = Some(SavedAs::to_saved(&$value.stored()));
        } else if $section($render).is_some_and(|section| section.$field.is_some()) {
            $section_mut($render).$field = None;
        }
    };
    (unless_default_in_section, $render:ident, $value:expr, $default:expr, $context:tt ; $section:ident / $section_mut:ident . $field:ident) => {
        $section_mut($render).$field =
            (!$value.is_default($default)).then(|| SavedAs::to_saved(&$value.stored()))
    };
}

macro_rules! declared_options {
    // A row whose live value sits inside a larger structure, and whose saved
    // value in a config field or section:
    //
    // * `live:` the field's path in `LiveParams`, `(path[index])` for one
    //   element of an array, or `(read / write)`, two functions, for a value
    //   that is no single field; `(read)` alone for a `save: joint` row
    //   with its own `set:` (see `nested_live!`);
    // * `config:` where it is saved, `(field)` of `RenderConfig` or
    //   `(section / section_mut . field)` (see `nested_saved!`);
    // * `save:` `always`, `unless_default`, `unless_default_unrounded`,
    //   `unless_default_in_section`, `joint`, `grid` or `polar` (see `nested_store!` and `nested_seed!`);
    // * `accept:` (a `Float` row, optional) a predicate a value must pass,
    //   from a client or the config, before it is bounded by the kind. A
    //   `grid` or `polar` row's seed does not consult it.
    //
    // A saved enum may be a `String` field, and a port an `i64` one (see
    // `SavedAs`). A row without `= $default` has no fixed default: the value
    // is the one the renderer was built with (`OptionDefault::Build`).
    // `published:` (optional) is the default the schema gives when it is not
    // `$default`: a row the build reads and a save omits at `$default`, yet
    // whose value the build derives.
    //
    // Each generates its `OptionSpec` alone, `nested::$name`; the field, its
    // default and the section are the structure's, so `$default` must be the
    // structure's default, or for the room, which the structure only holds
    // once seeded, the room an empty section seeds (the tests check it), or
    // for the values the structure leaves blank, which a renderer starts on
    // from here: the distance diffuse's threshold and curve, the polar grid,
    // the position interpolation, the master gain and the backend. One
    // invocation per module: it defines the modules `nested` and
    // `nested_defaults` (each row's `$default`).
    //
    // The generated seed brings a saved value within the row's kind, a float
    // after `accept:`, and notes it for the log when that changes it (not what the
    // reading before it changed: a port past `u16`, a grid of no cell). A
    // row's own `seed:` must bound what it reads as well: no value a file
    // holds reaches the live state out of its kind.
    (@nested $(
        $(#[doc = $doc:literal])*
        $name:ident: $cat:ident $(($ety:ty))? $(= $default:expr)? => {
            live: $first:tt $(. $live:ident)*,
            config: ($($config:tt)+),
            save: $save:ident,
            $(accept: $accept:expr,)?
            $(published: $published:expr,)?
            kind: $kind:expr,
            flags: $flags:expr,
            group: $group:expr,
            i18n: $i18n:expr,
            help: $help:expr,
            alias: $alias:expr,
            $(set: $set:expr,)?
            $(store: $store:expr,)?
            $(seed: $seed:expr,)?
        }
    )*) => {
        /// The declared defaults of the options that live in a larger
        /// structure, for the readers outside the rows. The structure's own
        /// `Default` must agree with them, but for the values it leaves
        /// blank, which a renderer starts on from here.
        #[allow(non_upper_case_globals, dead_code)]
        pub mod nested_defaults {
            use super::*;
            $(
                nested_default_const!($name: $cat $(($ety))? ; $($default)?);
            )*
        }

        /// The registry rows of the declared options that live in a larger
        /// structure, one constant each.
        #[allow(non_upper_case_globals)]
        pub(in crate::options) mod nested {
            use super::*;
            $(
                $(#[doc = $doc])*
                pub(in crate::options) const $name: OptionSpec = OptionSpec {
                    key: stringify!($name),
                    kind: $kind,
                    default: given_or!($($published)? ; nested_default!($cat $(($ety))? ; $($default)?)),
                    flags: $flags,
                    group: $group,
                    i18n_key: $i18n,
                    help_i18n_key: $help,
                    legacy_control_addr: $alias,
                    set: given_or!($($set)? ; |live: &mut LiveParams, raw: &RawOptionValue, _env: &OptionEnv| {
                        let value = <declared_ty!($cat $(($ety))?) as DeclaredValue>::from_raw_if(
                            raw,
                            $kind,
                            nested_accept!($cat $(($ety))? ; $($accept)?),
                        )?;
                        let canonical = value.canonical();
                        nested_live_set!(live . $first $(. $live)*, value);
                        Some(canonical)
                    }),
                    get_json: |live: &LiveParams| nested_live!(live . $first $(. $live)*).to_json(),
                    config_store: given_or!($($store)? ; |render: &mut RenderConfig, live: &LiveParams, _env: &OptionEnv| {
                        let value = &nested_live!(live . $first $(. $live)*);
                        nested_store!($save, render, value, nested_defaults::$name, (live, _env, $kind) ; $($config)+);
                    }),
                    config_seed: given_or!($($seed)? ; |live: &mut LiveParams, render: &RenderConfig, _env: &OptionEnv| {
                        nested_seed!(
                            $save stringify!($name) ; live . $first $(. $live)* ; $kind, render, _env ;
                            nested_saved!(render ; $($config)+)
                                .and_then(<declared_ty!($cat $(($ety))?) as SavedAs<_>>::from_saved) ;
                            |value| <declared_ty!($cat $(($ety))?) as DeclaredValue>::seeded(
                                value,
                                $kind,
                                nested_accept!($cat $(($ety))? ; $($accept)?),
                            )
                        );
                    }),
                };
            )*

            /// Every row of this declaration, for the tests.
            #[cfg(test)]
            #[allow(dead_code)]
            pub(in crate::options) const ROWS: &[OptionSpec] = &[$($name),*];
        }
    };

    ($(
        $(#[doc = $doc:literal])*
        $name:ident: $cat:ident $(($ety:ty))? = $default:expr => {
            kind: $kind:expr,
            flags: $flags:expr,
            group: $group:expr,
            i18n: $i18n:expr,
            help: $help:expr,
            alias: $alias:expr,
            $(set: $set:expr,)?
            $(store: $store:expr,)?
            $(seed: $seed:expr,)?
        }
    )*) => {
        /// The declared options' defaults: the one copy of each.
        #[allow(non_upper_case_globals)]
        pub mod defaults {
            use super::*;
            $(
                pub const $name: <declared_ty!($cat $(($ety))?) as DeclaredValue>::Default = $default;
            )*
        }

        /// The live values of the declared options (`LiveParams::options`).
        #[derive(Debug, Clone, PartialEq)]
        pub struct DeclaredOptions {
            $(
                $(#[doc = $doc])*
                pub $name: declared_ty!($cat $(($ety))?),
            )*
        }

        impl Default for DeclaredOptions {
            fn default() -> Self {
                Self {
                    $($name: DeclaredValue::from_default(defaults::$name),)*
                }
            }
        }

        /// The saved values of the declared options (`RenderConfig::options`,
        /// flattened into `render`). Absent = the default.
        #[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
        pub struct DeclaredOptionsConfig {
            $(
                $(#[doc = $doc])*
                #[serde(skip_serializing_if = "Option::is_none")]
                pub $name: Option<declared_ty!($cat $(($ety))?)>,
            )*
        }

        impl<'de> serde::Deserialize<'de> for DeclaredOptionsConfig {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Fields;
                impl<'de> serde::de::Visitor<'de> for Fields {
                    type Value = DeclaredOptionsConfig;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("the declared options")
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                        let mut config = DeclaredOptionsConfig::default();
                        // Which keys were read, apart from their value: a key
                        // given twice is refused, as the derived reading of
                        // the section did, even when the first read `null` or
                        // an enum value kept as unknown.
                        let mut seen = [false; DECLARED_KEYS.len()];
                        while let Some(key) = map.next_key::<String>()? {
                            let index = DECLARED_KEYS.iter().position(|k| *k == key);
                            if let Some(index) = index {
                                if std::mem::replace(&mut seen[index], true) {
                                    return Err(serde::de::Error::duplicate_field(DECLARED_KEYS[index]));
                                }
                            }
                            match key.as_str() {
                                $(
                                    stringify!($name) => {
                                        config.$name = map.next_value_seed(
                                            declared_seed!($cat $(($ety))?, stringify!($name)),
                                        )?;
                                    }
                                )*
                                _ => {
                                    map.next_value::<serde::de::IgnoredAny>()?;
                                }
                            }
                        }
                        Ok(config)
                    }
                }
                deserializer.deserialize_struct("DeclaredOptionsConfig", DECLARED_KEYS, Fields)
            }
        }

        /// Write one declared option into a config as a save would, absent at
        /// its default. (A row's `config_store` may do more: the
        /// synthetic-object master is always written, the phantom mode drops
        /// the legacy keys it replaced.)
        pub mod store {
            use super::*;
            $(
                pub fn $name(render: &mut RenderConfig, value: declared_ty!($cat $(($ety))?)) {
                    render.options.$name = (!value.is_default(defaults::$name)).then(|| value.stored());
                }
            )*
        }

        const DECLARED_KEYS: &[&str] = &[$(stringify!($name)),*];

        /// The enum-typed keys of [`DeclaredOptionsConfig`], for the save
        /// side of `config::unknown_values`.
        pub(crate) static DECLARED_ENUM_KEYS: &[Option<EnumKey<RenderConfig>>] = &[
            $(declared_enum_key!($cat $(($ety))?, $name),)*
        ];

        /// The registry rows of the declared options.
        pub(super) const DECLARED_ROWS: &[OptionSpec] = &[$(
            OptionSpec {
                key: stringify!($name),
                kind: $kind,
                default: declared_default!($cat $(($ety))?, defaults::$name),
                flags: $flags,
                group: $group,
                i18n_key: $i18n,
                help_i18n_key: $help,
                legacy_control_addr: $alias,
                set: given_or!($($set)? ; |live: &mut LiveParams, raw: &RawOptionValue, _env: &OptionEnv| {
                    let value = <declared_ty!($cat $(($ety))?) as DeclaredValue>::from_raw(raw, $kind)?;
                    let canonical = value.canonical();
                    live.options.$name = value;
                    Some(canonical)
                }),
                get_json: |live: &LiveParams| live.options.$name.to_json(),
                config_store: given_or!($($store)? ; |render: &mut RenderConfig, live: &LiveParams, _env: &OptionEnv| {
                    let value = &live.options.$name;
                    render.options.$name = (!value.is_default(defaults::$name)).then(|| value.stored());
                }),
                config_seed: given_or!($($seed)? ; |live: &mut LiveParams, render: &RenderConfig, _env: &OptionEnv| {
                    if let Some(value) = render.options.$name.clone().and_then(|value| {
                        noted(_env, stringify!($name), &value, value.clone().clamped($kind))
                    }) {
                        live.options.$name = value;
                    }
                }),
            },
        )*];
    };
}

use super::{
    ASSUMED_DIALOGUE_LEVEL_DB_KIND, AUTO_GAIN_CEILING_DB_KIND, BINAURAL_LFE_GAIN_DB_KIND,
    CROSSOVER, CROSSOVER_FIR_TRANSITION_RATIO_KIND, DIALOGUE_GAIN_DB_KIND, DRC_WEIGHT_KIND,
    SAMPLE_RAMP_STRIDE_KIND,
};

declared_options! {
    /// Where the 4.x/5.x surround pair (`Ls`/`Rs`) is placed through the
    /// virtual bed: side or back. Consulted only for channel content without
    /// dedicated back channels; 7.x sources ignore it.
    surround_placement: Enum(SurroundPlacement) = SurroundPlacement::Side => {
        kind: OptionKind::Enum(&["side", "back"]),
        flags: OptionFlags::REPLAN,
        group: None,
        i18n: "twoDSources.surroundLabel",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_SURROUND_PLACEMENT),
    }

    /// Global permission for renderer-synthesized objects. When false, both the
    /// phantom extractor and the height generator are bypassed without clearing
    /// their configured selections or parameters.
    synthetic_objects_enabled: Bool = false => {
        kind: OptionKind::Bool,
        flags: OptionFlags::REPLAN,
        group: None,
        i18n: "twoDSources.syntheticObjectsLabel",
        help: Some("help.syntheticObjects"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_SYNTHETIC_OBJECTS),
        // Always saved, false included: an explicit false must keep
        // suppressing remembered non-off child selections after a reload.
        store: |render: &mut RenderConfig, live: &LiveParams, _env: &OptionEnv| {
            render.options.synthetic_objects_enabled = Some(live.options.synthetic_objects_enabled);
        },
    }

    /// Decode on a thread of its own, overlapping the render (a performance
    /// switch). Honoured by the liborender engine only when its host lets the
    /// option decide (`orender_set_option("decode_thread", "live")`), since the
    /// host must then stamp its output from the input timestamps carried with the
    /// audio and drain at end of stream. The standalone renderer always decodes on
    /// its own thread: it takes, publishes and saves the value for the player
    /// that shares its config, and ignores it.
    decode_thread: Bool = false => {
        kind: OptionKind::Bool,
        // No REPLAN: nothing synthesized depends on where decoding runs.
        // Embedded only: the standalone renderer always decodes on a thread
        // of its own, so there the option is inert.
        flags: OptionFlags::EMBEDDED_ONLY,
        group: None,
        i18n: "renderer.decodeThreadLabel",
        help: Some("help.decodeThread"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_DECODE_THREAD),
    }

    /// How output channels map to device ports: positionless `ByIndex` (port N
    /// = layout speaker N) or positional `ByName`. Consulted when the output
    /// stream is (re)configured.
    output_channel_mapping: Enum(OutputChannelMapping) = OutputChannelMapping::ByIndex => {
        kind: OptionKind::Enum(&["by_index", "by_name"]),
        flags: OptionFlags::NONE,
        group: None,
        i18n: "audio.channelMapping",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_OUTPUT_CHANNEL_MAPPING),
    }

    /// The bed→height object generator (2D upmix): synthesizes height objects
    /// from channel-based content so a height-capable layout (7.1.4, …) is
    /// exercised when the source has no height. Empty / `"none"` = disabled.
    /// Consulted only for channel content without spatial objects. Each generator
    /// keeps its own parameter values (the plugin store is keyed by generator
    /// id), so a change of selection clears nothing.
    object_generator_id: Str = "" => {
        kind: OptionKind::Str,
        flags: OptionFlags::REPLAN,
        group: None,
        i18n: "twoDSources.objectGeneratorLabel",
        help: Some("help.objectGenerator"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_OBJECT_GENERATOR),
    }

    /// Phantom-source extraction algorithm. `Off` disables only this stage; the
    /// synthesized-object master may independently suppress it.
    phantom_extract_mode: Enum(PhantomExtractMode) = PhantomExtractMode::Off => {
        kind: OptionKind::Enum(&["off", "broadband", "spectral"]),
        flags: OptionFlags::REPLAN,
        group: None,
        i18n: "twoDSources.phantomLabel",
        help: Some("help.phantomExtract"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_PHANTOM_EXTRACT),
        set: |live: &mut LiveParams, raw: &RawOptionValue, _env: &OptionEnv| {
            let mode = match raw {
                RawOptionValue::Str(s) => PhantomExtractMode::from_str(s)?,
                // The old boolean address: enabling selects the historical
                // broadband default.
                RawOptionValue::Number(n) => {
                    if *n == 0.0 {
                        PhantomExtractMode::Off
                    } else {
                        PhantomExtractMode::Broadband
                    }
                }
                RawOptionValue::Bool(false) => PhantomExtractMode::Off,
                RawOptionValue::Bool(true) => PhantomExtractMode::Broadband,
                RawOptionValue::Numbers(_) | RawOptionValue::Null => return None,
            };
            live.options.phantom_extract_mode = mode;
            Some(mode.as_str().to_string())
        },
        // Also drops the legacy keys the mode replaced.
        store: |render: &mut RenderConfig, live: &LiveParams, _env: &OptionEnv| {
            let mode = live.options.phantom_extract_mode;
            render.options.phantom_extract_mode =
                (!mode.is_default(defaults::phantom_extract_mode)).then_some(mode);
            render.phantom_enabled = None;
            if let Some(params) = render.phantom_params.as_mut() {
                params.remove("method");
                if params.is_empty() {
                    render.phantom_params = None;
                }
            }
        },
    }

    /// Crossover filter implementation: minimum-latency IIR (`lr4`) or
    /// linear-phase FIR (`fir`, ~0.1 s of latency). The speaker stage compares it
    /// against the bank it built every frame, so a flip takes effect without a
    /// topology change.
    crossover_type: Enum(CrossoverType) = CrossoverType::Lr4 => {
        kind: OptionKind::Enum(&["lr4", "fir"]),
        // No REPLAN: the speaker stage compares the live value against the
        // bank it built every frame and rebuilds the filter bank itself; no
        // synthesized-object topology depends on it.
        flags: OptionFlags::NONE,
        group: Some(&CROSSOVER),
        i18n: "renderer.crossoverTypeLabel",
        help: Some("help.crossoverType"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_CROSSOVER_TYPE),
    }

    /// FIR crossover transition width as a fraction of the lowest cutoff (the
    /// Kaiser design's `transition_ratio`): smaller = steeper bands but more
    /// taps, latency and ringing. Only consulted by the `fir` engine; the speaker
    /// stage rebuilds the bank live when it moves.
    crossover_fir_transition_ratio: Float = 0.5 => {
        kind: CROSSOVER_FIR_TRANSITION_RATIO_KIND,
        // No REPLAN, same as crossover_type.
        flags: OptionFlags::NONE,
        group: Some(&CROSSOVER),
        i18n: "renderer.crossoverTransitionLabel",
        help: Some("help.crossoverFirTransition"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_CROSSOVER_FIR_TRANSITION_RATIO),
    }

    // ── Gain stage, loudness, transitions, DRC ──────────────────────────
    //
    // The flat snapshot keys (`autoGain`, `autoGainCeilingDb`, `rampMode`,
    // `/state/loudness` `enabled`, `/state/input` `drcMode` / `drcWeight`)
    // are still emitted. None re-plans anything: they are read per frame
    // (gain stage, ramps) or pushed to the decoder.

    /// Automatic gain reduction: the gain stage permanently lowers the output
    /// gain on detected clipping (peak hold, no recovery).
    auto_gain: Bool = false => {
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "autoGain.title",
        help: Some("help.master.autoGain"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_AUTO_GAIN),
    }

    /// Ceiling (dBFS) auto-gain corrects detected peaks down to. Clipping is
    /// detected at 0 dBFS (peak > 1.0); when it fires, the master gain is lowered
    /// so the peak lands at this level, leaving headroom so corrections fire less
    /// often.
    auto_gain_ceiling_db: Float = -1.0 => {
        kind: AUTO_GAIN_CEILING_DB_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "autoGain.ceiling",
        help: Some("help.master.ceiling"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_AUTO_GAIN_CEILING),
        // An infinity is refused, not brought to a bound as most flat rows
        // bring it.
        seed: |live: &mut LiveParams, render: &RenderConfig, env: &OptionEnv| {
            if let Some(db) = render.options.auto_gain_ceiling_db.and_then(|db| {
                noted(env, "auto_gain_ceiling_db", &db, db.seeded(AUTO_GAIN_CEILING_DB_KIND, |_| true))
            }) {
                live.options.auto_gain_ceiling_db = db;
            }
        },
    }

    /// Apply the stream's loudness (dialogue normalisation) metadata.
    use_loudness: Bool = false => {
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "section.loudness",
        help: Some("help.drc.loudness"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_LOUDNESS),
    }

    /// With `use_loudness`, correct a stream that states no dialogue level as
    /// if it stated `assumed_dialogue_level_db`. A stated level always wins.
    assume_dialogue_level: Bool = false => {
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "input.assume_dialogue_level",
        help: Some("help.drc.assumeDialogueLevel"),
        alias: LegacyAddr::None,
    }

    /// The dialogue level (dBFS) `assume_dialogue_level` goes by: a guess,
    /// -27 being a common level for film and television.
    assumed_dialogue_level_db: Float = -27.0 => {
        kind: ASSUMED_DIALOGUE_LEVEL_DB_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "input.assumed_dialogue_level",
        help: Some("help.drc.assumeDialogueLevel"),
        alias: LegacyAddr::None,
    }

    /// Ramp processing mode for object moves and gain transitions.
    ramp_mode: Enum(RampMode) = RampMode::Sample => {
        kind: OptionKind::Enum(&["off", "frame", "interp", "sample"]),
        flags: OptionFlags::NONE,
        group: None,
        i18n: "audio.rampMode",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_RAMP_MODE),
    }

    /// `RampMode::Sample`: samples between two gain lookups of a moving object,
    /// interpolated linearly in between; 1 is a lookup per sample. In
    /// `[1, MAX_SAMPLE_RAMP_STRIDE]`. No REPLAN: the speaker stage reads it every
    /// block, so a change mid-movement takes effect at the next segment.
    sample_ramp_stride: Int = 8 => {
        kind: SAMPLE_RAMP_STRIDE_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "audio.sampleRampStride",
        help: Some("help.audio.sampleRampStride"),
        alias: LegacyAddr::None,
    }

    /// Take the steps of the payload's grid out of the objects' movements: a
    /// slow one arrives as a staircase, and is redrawn as a smooth path within
    /// half a step of it. Off by default: it departs from the positions the
    /// stream states. It needs half a second of the stream ahead, so a live
    /// input plays as without it, and so does a player that has not said it
    /// can wait (`orender_set_option("look_ahead", "live")`); `/state/input`
    /// says what became of it (`ObjectCurvesState`). No REPLAN: it rewrites
    /// the objects' updates and nothing synthesized depends on them.
    object_curves: Bool = false => {
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "renderer.objectCurvesLabel",
        help: Some("help.objectCurves"),
        alias: LegacyAddr::None,
    }

    /// Dynamic Range Control mode. Free-form: the modes are the bridge's
    /// (`supportedDrcModes` on `/state/input`), not a set the renderer knows.
    drc_mode: Str = "Off" => {
        kind: OptionKind::Str,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "input.drc",
        help: Some("help.drc.mode"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_INPUT_DRC_MODE),
    }

    /// DRC weighting in [0, 1]: 1 applies the full bridge-decoded DRC gain, 0
    /// bypasses it, values between scale the dB reduction linearly
    /// (effective_gain = bridge_gain.powf(drc_weight)).
    drc_weight: Float = 1.0 => {
        kind: DRC_WEIGHT_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "input.drc_weight",
        help: Some("help.drc.weight"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_INPUT_DRC_WEIGHT),
        // An infinity is refused, as no number is.
        seed: |live: &mut LiveParams, render: &RenderConfig, env: &OptionEnv| {
            if let Some(weight) = render.options.drc_weight.and_then(|weight| {
                noted(env, "drc_weight", &weight, weight.seeded(DRC_WEIGHT_KIND, |_| true))
            }) {
                live.options.drc_weight = weight;
            }
        },
    }

    /// Room correction: run each output's correction filter
    /// (`Speaker::correction_filter`). Off keeps the outputs going through the
    /// stage unfiltered, so the latency does not move under an A/B
    /// comparison. No REPLAN: the stage compares it every frame.
    output_correction: Bool = true => {
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "outputCorrection.enabled",
        help: Some("help.outputCorrection.enabled"),
        alias: LegacyAddr::None,
    }

    /// Gain in dB on the channels the bridge tags as dialogue
    /// (`FormatBridge::channel_tags`); 0 leaves them as the stream mixed them.
    /// Applied with the PCM conversion, so before the upmix stages.
    dialogue_gain_db: Float = 0.0 => {
        kind: DIALOGUE_GAIN_DB_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "input.dialogue_gain",
        help: Some("help.drc.dialogueGain"),
        alias: LegacyAddr::None,
    }

    /// The LFE's level in headphones, in dB over a main channel's bass in
    /// each ear (`binaural::lfe`). +10 is the in-band gain the LFE is mixed
    /// for, which on loudspeakers the subwoofer's calibration adds after
    /// the engine and which the binaural render has to add itself. Read
    /// every frame; the speaker path does not use it (its LFE output stays
    /// at unity).
    binaural_lfe_gain_db: Float = crate::binaural::lfe::DEFAULT_GAIN_DB => {
        kind: BINAURAL_LFE_GAIN_DB_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.lfeGain",
        help: Some("help.binaural.lfeGain"),
        alias: LegacyAddr::None,
    }
}

// The registry rows declared at a nested path (`@nested`), listed in
// `NESTED_ROWS` at the place each row had. Their defaults must be the
// live structure's (`BinauralReverb`, `BrirLiveParams` and
// `BinauralLiveParams::default`), and for the room the room an empty
// section seeds (`config_fields::room`): the tests check it. The distance
// diffuse's threshold and curve, the polar grid, the position interpolation
// and the master gain are blank there: a renderer starts on the declared
// defaults (`construction_live_params`).
//
// Most binaural rows are saved always, as the hand-written rows were: the
// early reflections in `binaural.reflections`, the late reverb in
// `binaural.reverb`, the scalars and the two modes in `binaural`. A client
// value is bounded by its kind, a saved one too after its predicate.
// The tracker's OSC address and port are absent at their default, in a section
// written all the same; its source gives its own store and seed, for the
// unknown one a file may hold. So do the HRIR source, for the SOFA and BRIR
// files it names, and the BRIR head tracking, whose `auto` is an absent
// boolean in the file.
// The room rows give their own store and seed (`save: joint`): the room is
// saved whole by `room_ratio`'s row (the centre blend on its own) and every
// room row is seeded from the whole room (`config_fields::room::resolve`).
// The distance rows and the HRIR lattice are absent at their default; their
// enums are strings in the file.
// The evaluation grid (`save: grid`: the mode, the cartesian sizes and the
// negative z) is the user's only while it is forced, so it is saved then
// alone, and seeded as the grid the config says. The polar grid (`save:
// polar`) is the user's whatever the source; its step count is quantized, so
// it is seeded laid out (`configured_polar_grid`).
// The hybrid rows are always seeded, an absent key as the default. The backend
// ids are checked against the registered backends, so their rows give their own
// set and seed; the master gain, saved in decibels, its own store and seed.
declared_options! { @nested
    /// A switch.
    reverb_enabled: Bool = false => {
        live: binaural.reverb.enabled,
        config: (reverb_cfg / reverb_cfg_mut . enabled),
        save: always,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.lateReverb",
        help: Some("help.binaural.lateReverb"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_ENABLED),
    }
    /// Its level, any value bounded to 0–1.
    reverb_level: Float = 0.25 => {
        live: binaural.reverb.level,
        config: (reverb_cfg / reverb_cfg_mut . level),
        save: always,
        kind: UNIT_LEVEL_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.reverbLevel",
        help: Some("help.binaural.reverbLevel"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_LEVEL),
    }
    /// Its decay time: positive.
    reverb_rt60_s: Float = 0.35 => {
        live: binaural.reverb.rt60_s,
        config: (reverb_cfg / reverb_cfg_mut . rt60_s),
        save: always,
        accept: positive,
        kind: RT60_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.rt60",
        help: Some("help.binaural.rt60"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_RT60),
    }
    /// Its pre-delay: not negative.
    reverb_predelay_ms: Float = 20.0 => {
        live: binaural.reverb.predelay_ms,
        config: (reverb_cfg / reverb_cfg_mut . predelay_ms),
        save: always,
        accept: non_negative,
        kind: PREDELAY_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.reverbPredelay",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_PREDELAY),
    }
    /// Its size: positive.
    reverb_size: Float = 1.0 => {
        live: binaural.reverb.size,
        config: (reverb_cfg / reverb_cfg_mut . size),
        save: always,
        accept: positive,
        kind: REVERB_SIZE_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.reverbSize",
        help: Some("help.binaural.reverbSize"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_SIZE),
    }
    /// The bass decay, as a ratio of the decay time: positive.
    reverb_rt60_low_ratio: Float = 1.0 => {
        live: binaural.reverb.rt60_low_ratio,
        config: (reverb_cfg / reverb_cfg_mut . rt60_low_ratio),
        save: always,
        accept: positive,
        kind: RT60_RATIO_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.reverbBassDecay",
        help: Some("help.binaural.reverbBassDecay"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_RT60_LOW_RATIO),
    }
    /// The treble decay, as a ratio of the decay time: positive.
    reverb_rt60_high_ratio: Float = 1.0 => {
        live: binaural.reverb.rt60_high_ratio,
        config: (reverb_cfg / reverb_cfg_mut . rt60_high_ratio),
        save: always,
        accept: positive,
        kind: RT60_RATIO_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.reverbTrebleDecay",
        help: Some("help.binaural.reverbTrebleDecay"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_RT60_HIGH_RATIO),
    }
    /// The longest response kept, in seconds (`0` = whole responses).
    brir_max_length_s: Float = 2.0 => {
        live: binaural.brir.max_length_s,
        config: (binaural_cfg / binaural_cfg_mut . brir_max_length_s),
        save: always,
        accept: non_negative,
        kind: BRIR_MAX_LENGTH_KIND,
        flags: OptionFlags::NONE,
        group: Some(&BRIR),
        i18n: "binaural.brirMaxLength",
        help: Some("help.binaural.brirMaxLength"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_BRIR_MAX_LENGTH),
    }
    /// Decibels below a response's total energy at which its tail is cut:
    /// positive.
    brir_tail_floor_db: Float = 60.0 => {
        live: binaural.brir.tail_floor_db,
        config: (binaural_cfg / binaural_cfg_mut . brir_tail_floor_db),
        save: always,
        accept: positive,
        kind: BRIR_TAIL_FLOOR_KIND,
        flags: OptionFlags::NONE,
        group: Some(&BRIR),
        i18n: "binaural.brirTailFloor",
        help: Some("help.binaural.brirTailFloor"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_BRIR_TAIL_FLOOR),
    }
    /// The level of the room against the direct sound, in decibels, above
    /// the BRIR's split frequency (`0` = as measured).
    brir_room_level_db: Float = 0.0 => {
        live: binaural.brir.room_level_db,
        config: (binaural_cfg / binaural_cfg_mut . brir_room_level_db),
        save: always,
        kind: BRIR_ROOM_LEVEL_KIND,
        flags: OptionFlags::NONE,
        group: Some(&BRIR),
        i18n: "binaural.brirRoomLevel",
        help: Some("help.binaural.brirRoomLevel"),
        alias: LegacyAddr::None,
    }
    /// The metres one ADM unit stands for.
    binaural_unit_scale_m: Float = 1.0 => {
        live: binaural.unit_scale_m,
        config: (binaural_cfg / binaural_cfg_mut . unit_scale_m),
        save: always,
        accept: positive,
        kind: UNIT_SCALE_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.distanceScale",
        help: Some("help.binaural.distanceScale"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_UNIT_SCALE),
    }
    /// The effective head radius for the ITD model, in metres: positive.
    binaural_head_radius_m: Float = crate::binaural::itd::DEFAULT_HEAD_RADIUS_M => {
        live: binaural.head_radius_m,
        config: (binaural_cfg / binaural_cfg_mut . head_radius_m),
        save: always,
        accept: positive,
        kind: HEAD_RADIUS_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.headRadius",
        help: Some("help.binaural.headRadius"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_HEAD_RADIUS),
    }
    /// The distance low-pass on the direct path (air absorption).
    binaural_air_absorption: Bool = true => {
        live: binaural.air_absorption,
        config: (binaural_cfg / binaural_cfg_mut . air_absorption),
        save: always,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.airAbsorption",
        help: Some("help.binaural.airAbsorption"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_AIR_ABSORPTION),
    }
    /// The HRIR set divided by its own diffuse-field response.
    binaural_diffuse_field_eq: Bool = crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ => {
        live: binaural.diffuse_field_eq,
        config: (binaural_cfg / binaural_cfg_mut . diffuse_field_eq),
        save: always,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.diffuseFieldEq",
        help: Some("help.binaural.diffuseFieldEq"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_DIFFUSE_FIELD_EQ),
    }
    /// The direct path reads positions on a sphere rather than a cube.
    binaural_sphere_coordinates: Bool = false => {
        live: binaural.sphere_coordinates,
        config: (binaural_cfg / binaural_cfg_mut . sphere_coordinates),
        save: always,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.sphereCoordinates",
        help: Some("help.binaural.sphereCoordinates"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_SPHERE_COORDINATES),
    }
    /// The room every position is scaled by before panning:
    /// `[width, length (front), height]`. Saved whole (rear and lower
    /// included) by this row, in metres or in ratios next to their scale
    /// (`config_fields::room::store`), and seeded from the whole
    /// room (`config_fields::room::resolve`), each ratio bounded as a
    /// client write is.
    room_ratio: FloatArray([f32; 3]) = [1.0, 2.0, 1.0] => {
        live: room_ratio,
        config: (room_ratio),
        save: joint,
        kind: ROOM_RATIO_KIND,
        flags: OptionFlags::NONE,
        group: Some(&ROOM),
        i18n: "room.summary.ratio",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO),
        store: |render, live, _env| {
            crate::config_fields::room::store(
                render,
                live.room_ratio,
                live.room_ratio_rear,
                live.room_ratio_lower,
            )
        },
        seed: |live, render, _env| {
            if let Some(room) = configured_room(render) {
                live.room_ratio = room.ratio;
            }
        },
    }
    /// The rear extent: saved with the room by `room_ratio`; an absent one
    /// follows the configured length.
    room_ratio_rear: Float = 2.0 => {
        live: room_ratio_rear,
        config: (room_ratio_rear),
        save: joint,
        kind: ROOM_EXTENT_KIND,
        flags: OptionFlags::NONE,
        group: Some(&ROOM),
        i18n: "room.axis.rear",
        help: Some("help.room.rear"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO_REAR),
        store: |_render, _live, _env| {},
        seed: |live, render, _env| {
            if let Some(room) = configured_room(render) {
                live.room_ratio_rear = room.rear;
            }
        },
    }
    /// The lower extent: saved with the room by `room_ratio`.
    room_ratio_lower: Float = crate::config_fields::room::DEFAULT_LOWER => {
        live: room_ratio_lower,
        config: (room_ratio_lower),
        save: joint,
        kind: ROOM_EXTENT_KIND,
        flags: OptionFlags::NONE,
        group: Some(&ROOM),
        i18n: "room.axis.lower",
        help: Some("help.room.lower"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO_LOWER),
        store: |_render, _live, _env| {},
        seed: |live, render, _env| {
            if let Some(room) = configured_room(render) {
                live.room_ratio_lower = room.lower;
            }
        },
    }
    /// The front/rear depth-scale blend at the listener: saved on its own,
    /// always, to six decimals; seeded with the room (none when the room is
    /// malformed).
    room_ratio_center_blend: Float = crate::config_fields::room::DEFAULT_CENTER_BLEND => {
        live: room_ratio_center_blend,
        config: (room_ratio_center_blend),
        save: joint,
        kind: ROOM_CENTER_BLEND_KIND,
        flags: OptionFlags::NONE,
        group: Some(&ROOM),
        i18n: "room.centerBlend",
        help: Some("help.room.centerBlend"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO_CENTER_BLEND),
        store: |render, live, _env| {
            crate::config_fields::room::store_center_blend(render, live.room_ratio_center_blend)
        },
        seed: |live, render, _env| {
            if let Some(room) = configured_room(render) {
                live.room_ratio_center_blend = room.center_blend;
            }
        },
    }
    /// The distance attenuation model. A malformed one fails the renderer
    /// build and the profile switch before any seed runs; the seed leaves the
    /// live one alone.
    vbap_distance_model: Enum(DistanceModel) = DistanceModel::None => {
        live: distance_model,
        config: (vbap_distance_model),
        save: unless_default,
        kind: OptionKind::Enum(DISTANCE_MODELS),
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_MODEL),
        i18n: "distance.model",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_DISTANCE_MODEL),
    }
    /// The metric it reads a position with.
    distance_model_metric: Enum(DistanceMetric) = DistanceMetric::Spherical => {
        live: distance_model_metric,
        config: (distance_model_metric),
        save: unless_default,
        kind: OptionKind::Enum(DISTANCE_METRICS),
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_MODEL),
        i18n: "distance.metric",
        help: Some("help.distanceModel.metric"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_DISTANCE_MODEL_METRIC),
    }
    /// The distance diffuse: each object blended with a mirror image of itself.
    distance_diffuse: Bool = false => {
        live: use_distance_diffuse,
        config: (distance_diffuse),
        save: unless_default,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_DIFFUSE),
        i18n: "distance.enable",
        help: None,
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
            tail: "enabled",
        },
    }
    /// The distance from which the blend is all direct.
    distance_diffuse_threshold: Float = 1.0 => {
        live: distance_diffuse_threshold,
        config: (distance_diffuse_threshold),
        save: unless_default_unrounded,
        kind: DISTANCE_DIFFUSE_THRESHOLD_KIND,
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_DIFFUSE),
        i18n: "distance.threshold",
        help: Some("help.distanceDiffuse.threshold"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
            tail: "threshold",
        },
    }
    /// The curve exponent of the blend.
    distance_diffuse_curve: Float = 1.0 => {
        live: distance_diffuse_curve,
        config: (distance_diffuse_curve),
        save: unless_default_unrounded,
        kind: DISTANCE_DIFFUSE_CURVE_KIND,
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_DIFFUSE),
        i18n: "distance.curve",
        help: Some("help.distanceDiffuse.curve"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
            tail: "curve",
        },
    }
    /// The metric the diffuse reads a position with.
    distance_diffuse_metric: Enum(DistanceMetric) = DistanceMetric::Spherical => {
        live: distance_diffuse_metric,
        config: (distance_diffuse_metric),
        save: unless_default,
        kind: OptionKind::Enum(DISTANCE_METRICS),
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_DIFFUSE),
        i18n: "distance.metric",
        help: Some("help.distanceDiffuse.metric"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
            tail: "metric",
        },
    }
    /// The axes the mirror image negates.
    distance_diffuse_mirror_axes: Enum(MirrorAxes) = MirrorAxes::VERTICAL_AXIS => {
        live: distance_diffuse_mirror_axes,
        config: (distance_diffuse_mirror_axes),
        save: unless_default,
        kind: OptionKind::Enum(MIRROR_AXES),
        flags: OptionFlags::NONE,
        group: Some(&DISTANCE_DIFFUSE),
        i18n: "distance.mirrorAxes",
        help: Some("help.distanceDiffuse.mirrorAxes"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
            tail: "mirror_axes",
        },
    }
    /// How finely the HRIR set follows a direction. No REPLAN: the lattice only
    /// gates a per-block cache in the binaural stage, it does not change any
    /// synthesized-object topology.
    hrir_update_lattice: Enum(HrirUpdateLattice) = HrirUpdateLattice::Exact => {
        live: binaural.hrir_update_lattice,
        config: (binaural_cfg / binaural_cfg_mut . hrir_update_lattice),
        save: unless_default,
        kind: OptionKind::Enum(&["exact", "fine", "balanced", "coarse"]),
        flags: OptionFlags::NONE,
        group: Some(&HRIR_SOURCE),
        i18n: "binaural.hrirUpdateLatticeLabel",
        help: Some("help.hrirUpdateLattice"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_HRIR_UPDATE_LATTICE),
    }
    /// Where the evaluation grid comes from.
    evaluation_grid: Enum(EvaluationGridSource) = EvaluationGridSource::Bridge => {
        live: evaluation.source,
        config: (evaluation_grid),
        save: joint,
        kind: OptionKind::Enum(EVALUATION_GRID_SOURCES),
        flags: OptionFlags::NONE,
        group: Some(&EVALUATION),
        i18n: "evaluation.grid.followBridge",
        help: Some("help.eval.gridSource"),
        alias: LegacyAddr::None,
        // Following the bridge takes its hint; forcing the grid starts from
        // the table in force (the installed one, not one being built), so
        // nothing moves until it is edited.
        set: |live, raw, env| {
            let source = EvaluationGridSource::parse(raw_str(raw)?)?;
            if source != live.evaluation.source {
                live.evaluation.source = source;
                let grid = match source {
                    EvaluationGridSource::Bridge => live.evaluation.bridge_hint,
                    EvaluationGridSource::Custom => {
                        Some(env.installed_grid().unwrap_or_else(|| {
                            EvaluationGrid::of_live(live, env.preferred_evaluation_mode())
                        }))
                    }
                };
                if let Some(grid) = grid {
                    grid.apply(live);
                }
            }
            Some(source.canonical())
        },
        // Always written: a config this build saved is never migrated again.
        // As the grid's values, not by a renderer that never settled its grid.
        store: |render, live, env| {
            if env.grid_settled() {
                render.evaluation_grid = Some(live.evaluation.source.to_saved());
            }
        },
        seed: |live, render, _env| {
            live.evaluation.source =
                crate::evaluation_grid::resolve_config(render, live.evaluation.bridge_hint).source;
        },
    }
    /// The table the gains are read from. A forced grid has a concrete mode:
    /// `auto` would make it depend on the bridge again.
    render_evaluation_mode: Enum(LiveEvaluationMode) = LiveEvaluationMode::Auto => {
        live: evaluation.mode,
        config: (render_evaluation_mode),
        save: grid,
        kind: OptionKind::Enum(EVALUATION_MODES),
        flags: OptionFlags::BRIDGE_GRID,
        group: Some(&EVALUATION),
        i18n: "evaluation.title",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_RENDER_EVALUATION_MODE),
        set: |live, raw, _env| {
            let mode = LiveEvaluationMode::from_str(raw_str(raw)?)?;
            if mode == LiveEvaluationMode::Auto && grid_is_forced(live) {
                return None;
            }
            live.set_evaluation_mode(mode);
            Some(mode.canonical())
        },
    }
    /// The object-size intervals precomputed: 0 is a single table.
    evaluation_object_size_intervals: Int = 0 => {
        live: evaluation.object_size_intervals,
        config: (evaluation_object_size_intervals),
        save: unless_default,
        kind: OBJECT_SIZE_INTERVALS_KIND,
        flags: OptionFlags::NONE,
        group: Some(&EVALUATION),
        i18n: "evaluation.objectSizeIntervals",
        help: Some("help.eval.objectSizeIntervals"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_RENDER_EVALUATION_OBJECT_SIZE_INTERVALS),
    }
    /// The cells of the cartesian grid across the room.
    evaluation_cartesian_x_size: Int => {
        live: evaluation.cartesian.x_size,
        config: (evaluation_cartesian_x_size),
        save: grid,
        kind: GRID_CELLS_KIND,
        flags: OptionFlags::BRIDGE_GRID,
        group: Some(&EVALUATION),
        i18n: "evaluation.cartesian.xSize",
        help: Some("help.eval.cartesianGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
            tail: "x_size",
        },
    }
    /// Its cells along the room.
    evaluation_cartesian_y_size: Int => {
        live: evaluation.cartesian.y_size,
        config: (evaluation_cartesian_y_size),
        save: grid,
        kind: GRID_CELLS_KIND,
        flags: OptionFlags::BRIDGE_GRID,
        group: Some(&EVALUATION),
        i18n: "evaluation.cartesian.ySize",
        help: Some("help.eval.cartesianGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
            tail: "y_size",
        },
    }
    /// Its cells above the floor.
    evaluation_cartesian_z_size: Int => {
        live: evaluation.cartesian.z_size,
        config: (evaluation_cartesian_z_size),
        save: grid,
        kind: GRID_CELLS_KIND,
        flags: OptionFlags::BRIDGE_GRID,
        group: Some(&EVALUATION),
        i18n: "evaluation.cartesian.zSize",
        help: Some("help.eval.cartesianGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
            tail: "z_size",
        },
    }
    /// Its cells below the floor: none is a grid that stops at it.
    evaluation_cartesian_z_neg_size: Int => {
        live: evaluation.cartesian.z_neg_size,
        config: (evaluation_cartesian_z_neg_size),
        save: grid,
        kind: GRID_CELLS_OR_NONE_KIND,
        flags: OptionFlags::BRIDGE_GRID,
        group: Some(&EVALUATION),
        i18n: "evaluation.cartesian.zNegSize",
        help: Some("help.eval.cartesianGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
            tail: "z_neg_size",
        },
    }
    /// Positions below the floor keep their negative z.
    vbap_allow_negative_z: Bool => {
        live: evaluation.allow_negative_z,
        config: (vbap_allow_negative_z),
        save: grid,
        kind: OptionKind::Bool,
        flags: OptionFlags::BRIDGE_GRID,
        group: Some(&NEGATIVE_Z),
        i18n: "evaluation.allowNegativeZ",
        help: Some("help.eval.allowNegativeZ"),
        alias: LegacyAddr::None,
    }
    /// The azimuth cells of the polar grid across [-180°, +180°].
    vbap_azimuth_resolution: Int(i32) = 360 => {
        live: evaluation.polar.azimuth_values,
        config: (vbap_azimuth_resolution),
        save: polar,
        kind: GRID_CELLS_KIND,
        flags: OptionFlags::NONE,
        group: Some(&EVALUATION),
        i18n: "evaluation.polar.azimuth",
        help: Some("help.eval.polarGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
            tail: "azimuth_resolution",
        },
    }
    /// Its elevation cells. The build lays the default out over the 180° or the
    /// 90° it renders, so the schema gives none.
    vbap_elevation_resolution: Int(i32) = 180 => {
        live: evaluation.polar.elevation_values,
        config: (vbap_elevation_resolution),
        save: polar,
        published: OptionDefault::Build,
        kind: GRID_CELLS_KIND,
        flags: OptionFlags::NONE,
        group: Some(&EVALUATION),
        i18n: "evaluation.polar.elevation",
        help: Some("help.eval.polarGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
            tail: "elevation_resolution",
        },
    }
    /// Its distance cells.
    vbap_distance_res: Int(i32) = 8 => {
        live: evaluation.polar.distance_res,
        config: (vbap_distance_res),
        save: polar,
        kind: GRID_CELLS_KIND,
        flags: OptionFlags::NONE,
        group: Some(&EVALUATION),
        i18n: "evaluation.polar.distanceRes",
        help: Some("help.eval.polarGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
            tail: "distance_res",
        },
    }
    /// The distance it covers.
    vbap_distance_max: Float = 2.0 => {
        live: evaluation.polar.distance_max,
        config: (vbap_distance_max),
        save: polar,
        kind: POLAR_DISTANCE_MAX_KIND,
        flags: OptionFlags::NONE,
        group: Some(&EVALUATION),
        i18n: "evaluation.polar.distanceMax",
        help: Some("help.eval.polarGrid"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
            tail: "distance_max",
        },
    }
    /// Interpolates between neighbouring table cells on lookup. On by default,
    /// so only an explicit `false` is saved.
    render_evaluation_position_interpolation: Bool = true => {
        live: evaluation.position_interpolation,
        config: (render_evaluation_position_interpolation),
        save: unless_default,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "vbap.positionInterpolation",
        help: Some("help.vbap.positionInterpolation"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_RENDER_EVALUATION_POSITION_INTERPOLATION),
    }
    /// The render backend: a built-in id or alias, or any registered one. A
    /// config naming none that is registered leaves the live one alone.
    render_backend: Str = "vbap" => {
        live: backend_id,
        config: (render_backend),
        save: unless_default,
        kind: BACKENDS,
        flags: OptionFlags::NONE,
        group: Some(&BACKEND),
        i18n: "backend.title",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_RENDER_BACKEND),
        set: |live, raw, env| {
            let raw = raw_str(raw)?.trim();
            if raw.is_empty() {
                return None;
            }
            let id = resolve_backend(raw, env)?;
            live.backend_id = id.clone();
            Some(id)
        },
        seed: |live, render, env| {
            if let Some(id) = render
                .render_backend
                .as_deref()
                .and_then(|raw| resolve_backend(raw, env))
            {
                live.backend_id = id;
            }
        },
    }
    /// The hybrid backend's outer leg (blend ratio 1): any registered backend
    /// but a nested hybrid.
    hybrid_external_backend: Str = "vbap" => {
        live: hybrid.external_backend_id,
        config: (hybrid_external_backend),
        save: unless_default,
        kind: BACKENDS,
        flags: OptionFlags::NONE,
        group: Some(&BACKEND),
        i18n: "hybrid.external",
        help: Some("help.hybrid.external"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_HYBRID_PREFIX,
            tail: "external_backend",
        },
        set: |live, raw, env| {
            let id = resolve_hybrid_leg(raw_str(raw)?, env)?;
            live.hybrid.external_backend_id = id.clone();
            Some(id)
        },
        seed: |live, render, env| {
            live.hybrid.external_backend_id = configured_hybrid_leg(
                render.hybrid_external_backend.as_deref(),
                nested_defaults::hybrid_external_backend,
                env,
            );
        },
    }
    /// Its inner leg (blend ratio 0).
    hybrid_internal_backend: Str = "barycenter" => {
        live: hybrid.internal_backend_id,
        config: (hybrid_internal_backend),
        save: unless_default,
        kind: BACKENDS,
        flags: OptionFlags::NONE,
        group: Some(&BACKEND),
        i18n: "hybrid.internal",
        help: Some("help.hybrid.internal"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_HYBRID_PREFIX,
            tail: "internal_backend",
        },
        set: |live, raw, env| {
            let id = resolve_hybrid_leg(raw_str(raw)?, env)?;
            live.hybrid.internal_backend_id = id.clone();
            Some(id)
        },
        seed: |live, render, env| {
            live.hybrid.internal_backend_id = configured_hybrid_leg(
                render.hybrid_internal_backend.as_deref(),
                nested_defaults::hybrid_internal_backend,
                env,
            );
        },
    }
    /// The smoothing of its blend curve: 0 is piecewise linear, 1 a full spline.
    hybrid_curve_smoothing: Float = 0.0 => {
        live: hybrid.curve_smoothing,
        config: (hybrid_curve_smoothing),
        save: unless_default_unrounded,
        kind: HYBRID_CURVE_SMOOTHING_KIND,
        flags: OptionFlags::NONE,
        group: Some(&BACKEND),
        i18n: "hybrid.smoothing",
        help: Some("help.hybrid.smoothing"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_HYBRID_PREFIX,
            tail: "curve_smoothing",
        },
        set: |live, raw, _env| {
            let v = raw_float(raw, HYBRID_CURVE_SMOOTHING_KIND)?;
            // The old handler's tolerance: float noise is no change. A NaN
            // compares unequal to nothing, so it is replaced outright.
            let current = live.hybrid.curve_smoothing;
            if current.is_nan() || (current - v).abs() > 1e-6 {
                live.hybrid.curve_smoothing = v;
            }
            Some(v.canonical())
        },
        // Always seeded, absent as the default; but for no number, which
        // keeps the live value.
        seed: |live, render, env| {
            let saved = render
                .hybrid_curve_smoothing
                .unwrap_or(nested_defaults::hybrid_curve_smoothing);
            let seeded = saved.clamped(HYBRID_CURVE_SMOOTHING_KIND);
            if let Some(value) = noted(env, "hybrid_curve_smoothing", &saved, seeded) {
                live.hybrid.curve_smoothing = value;
            }
        },
    }
    /// The metric it reduces a position to the blend distance with: Chebyshev
    /// reaches 1 on the cube's surface, spherical √3 at a corner.
    hybrid_metric: Enum(DistanceMetric) = DistanceMetric::Chebyshev => {
        live: hybrid.metric,
        config: (hybrid_metric),
        save: unless_default,
        kind: OptionKind::Enum(DISTANCE_METRICS),
        flags: OptionFlags::NONE,
        group: Some(&BACKEND),
        i18n: "distance.metric",
        help: Some("help.hybrid.metric"),
        alias: LegacyAddr::Prefixed {
            prefix: osc_contract::CONTROL_HYBRID_PREFIX,
            tail: "metric",
        },
        // Always seeded: absent or unknown is the default.
        seed: |live, render, _env| {
            live.hybrid.metric = render
                .hybrid_metric
                .as_deref()
                .and_then(parsed)
                .unwrap_or(nested_defaults::hybrid_metric);
        },
    }
    /// The smoothing of the tracked orientation: 0 follows it at once.
    head_tracking_smoothing: Float = 0.2 => {
        live: binaural.tracking.smoothing,
        config: (head_tracking_cfg / head_tracking_cfg_mut . smoothing),
        save: always,
        kind: TRACKING_SMOOTHING_KIND,
        flags: OptionFlags::NONE,
        group: Some(&HEAD_TRACKING),
        i18n: "binaural.trackSmoothing",
        help: Some("help.binaural.trackSmoothing"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_SMOOTHING),
    }
    /// Flips the applied rotation, for a sensor whose motion comes out mirrored.
    head_tracking_invert: Bool = false => {
        live: binaural.tracking.invert,
        config: (head_tracking_cfg / head_tracking_cfg_mut . invert),
        save: always,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: Some(&HEAD_TRACKING),
        i18n: "binaural.invertRotation",
        help: Some("help.binaural.invertRotation"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_INVERT),
    }
    /// The OSC address the `osc` source listens on; empty disables tracking with
    /// it. The helper sources leave it and the format alone: they are what the
    /// user set for the OSC source, and come back with it.
    head_tracking_osc_address: Str = "" => {
        live: (tracking_address / set_tracking_address),
        config: (head_tracking_cfg / head_tracking_cfg_mut . osc_address),
        save: unless_default_in_section,
        kind: OptionKind::Str,
        flags: OptionFlags::NONE,
        group: Some(&HEAD_TRACKING),
        i18n: "binaural.oscAddressLabel",
        help: Some("help.binaural.oscAddress"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_ADDRESS),
        // Trimmed; a saved one is taken as written.
        set: |live, raw, _env| {
            let address = raw_str(raw)?.trim();
            set_tracking_address(live, address.to_string());
            Some(address.to_string())
        },
    }
    /// How the OSC message's values are read as an orientation.
    head_tracking_format: Enum(HeadTrackingFormat) = HeadTrackingFormat::Auto => {
        live: binaural.tracking.format,
        config: (head_tracking_cfg / head_tracking_cfg_mut . format),
        save: always,
        kind: OptionKind::Enum(&["auto", "quat", "rotvec", "euler"]),
        flags: OptionFlags::NONE,
        group: Some(&HEAD_TRACKING),
        i18n: "binaural.trackFormatLabel",
        help: Some("help.binaural.trackFormat"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_FORMAT),
    }
    /// Where the orientation comes from: OSC, or a tracker read by the helper.
    head_tracking_source: Enum(HeadTrackingSource) = HeadTrackingSource::Osc => {
        live: binaural.tracking.source,
        config: (head_tracking_cfg / head_tracking_cfg_mut . source),
        save: joint,
        kind: OptionKind::Enum(&HeadTrackingSource::ALL),
        flags: OptionFlags::NONE,
        group: Some(&HEAD_TRACKING),
        i18n: "binaural.trackSourceLabel",
        help: Some("help.binaural.trackSource"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_SOURCE),
        set: |live, raw, _env| {
            let source = HeadTrackingSource::parse(raw_str(raw)?)?;
            live.binaural.tracking.source = source;
            // A choice, the default included: it replaces whatever the
            // config held.
            live.binaural.tracking.unknown_source_kept = false;
            Some(source.as_str().to_string())
        },
        // Omitted at the default, except that a value this build does not
        // know (a newer build's source) is kept for as long as no source was
        // chosen: a save about something else must not lose it, while the
        // default chosen explicitly replaces it like any other source.
        store: |render, live, _env| {
            let tracking = &live.binaural.tracking;
            let ht = head_tracking_cfg_mut(render);
            if tracking.source.uses_helper() {
                ht.source = Some(tracking.source.as_str().to_string());
            } else if !tracking.unknown_source_kept
                || ht
                    .source
                    .as_deref()
                    .is_none_or(|s| HeadTrackingSource::parse(s).is_some())
            {
                ht.source = None;
            }
        },
        seed: |live, render, _env| {
            let stored = head_tracking_cfg(render).and_then(|h| h.source.as_deref());
            let known = stored.map(HeadTrackingSource::parse);
            live.binaural.tracking.unknown_source_kept = known == Some(None);
            match (stored, known) {
                (_, Some(Some(source))) => live.binaural.tracking.source = source,
                (Some(raw), _) => log::warn!(
                    "render.binaural.head_tracking.source: unknown value '{raw}', \
                     using osc (the value is kept in the file until a source is chosen)"
                ),
                _ => {}
            }
        },
    }
    /// The UDP port of the `sony` source.
    head_tracking_sony_port: Int(u16) = DEFAULT_SONY_PORT => {
        live: binaural.tracking.sony_port,
        config: (head_tracking_cfg / head_tracking_cfg_mut . sony_port),
        save: unless_default_in_section,
        kind: SONY_PORT_KIND,
        flags: OptionFlags::NONE,
        group: Some(&HEAD_TRACKING),
        i18n: "binaural.trackSonyPortLabel",
        help: Some("help.binaural.trackSonyPort"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_SONY_PORT),
    }
    /// The linear gain of each ear, left then right. The pre-registry address
    /// sets one ear by index and stays hand-wired; this row has no address of
    /// its own.
    binaural_ear_gains: FloatArray([f32; 2]) = [1.0, 1.0] => {
        live: (ear_gains / set_ear_gains),
        config: (binaural_cfg / binaural_cfg_mut . ear_gains),
        save: always,
        kind: EAR_GAINS_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.earGains",
        help: None,
        alias: LegacyAddr::None,
        // Each ear on its own: one out of range is left alone, not bounded.
        seed: |live, render, _env| {
            if let Some(saved) = binaural_cfg(render).and_then(|b| b.ear_gains) {
                for (ear, gain) in live.binaural.ears.iter_mut().zip(saved) {
                    if clamp_to(EAR_GAINS_KIND, gain) == gain {
                        ear.gain = gain;
                    }
                }
            }
        },
    }
    /// The master gain, linear, under the rule every gain path shares
    /// (`live_params::is_settable_gain`): a client's negative gain, or one above
    /// the ceiling, is refused, as `/control/realtime/master_gain` does, never
    /// bounded into a level nobody asked for. The file stores decibels.
    master_gain: Float = 1.0 => {
        live: master_gain,
        config: (master_gain),
        save: joint,
        accept: is_settable_gain,
        kind: MASTER_GAIN_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "master.title",
        help: Some("help.master.gain"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_GAIN),
        // Absent within 0.01 dB of the default, which is inaudible: the
        // decibels come from the linear gain.
        store: |render, live, _env| {
            let db = linear_to_db(live.master_gain);
            let default_db = linear_to_db(nested_defaults::master_gain);
            let at_default = (db - default_db).abs() <= 0.01;
            render.master_gain = (!at_default).then_some(db);
        },
        // The file has decibels, the option (and the log's "using") a linear
        // gain: a value not taken is noted in both.
        seed: |live, render, env| {
            if let Some(db) = render.master_gain {
                let saved = db_to_linear(db);
                let seeded = saved.seeded(MASTER_GAIN_KIND, |_| true);
                // Judged in decibels, as a Save writes it: the greatest gain
                // reads back a rounding past itself.
                let greatest = linear_to_db(crate::live_params::MAX_LINEAR_GAIN);
                if seeded.is_none() || db > greatest {
                    env.note("master_gain", format!("{db} dB, a gain of {saved},"));
                }
                if let Some(gain) = seeded {
                    live.master_gain = gain;
                }
            }
        },
    }
    /// What the renderer feeds: the speakers, or headphones.
    output_mode: Enum(OutputMode) = OutputMode::SpeakerArray => {
        live: binaural.output_mode,
        config: (binaural_cfg / binaural_cfg_mut . output_mode),
        save: always,
        kind: OptionKind::Enum(&["speaker", "binaural"]),
        flags: OptionFlags::NONE,
        group: None,
        i18n: "outputMode.selectTitle",
        help: Some("help.outputMode"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_OUTPUT_MODE),
    }
    /// How the binaural stage sources its HRTF inputs.
    binaural_mode: Enum(BinauralMode) = BinauralMode::Direct => {
        live: binaural.mode,
        config: (binaural_cfg / binaural_cfg_mut . mode),
        save: always,
        kind: OptionKind::Enum(&["direct", "cascaded"]),
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.mode",
        help: None,
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_MODE),
    }
    /// The HRIR set, as a selector (`saf`, `sofa:<path>`, `brir:<path>`,
    /// `pinna:<preset>:<d>:<depth>`, …).
    hrir_source: Str = "saf" => {
        live: (hrir_source_text),
        config: (binaural_cfg / binaural_cfg_mut . hrir_source),
        save: joint,
        kind: OptionKind::Str,
        flags: OptionFlags::NONE,
        group: Some(&HRIR_SOURCE),
        i18n: "binaural.hrtfSource",
        help: Some("help.binaural.hrtf"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_HRIR_SOURCE),
        set: |live, raw, _env| {
            let raw = raw_str(raw)?.trim();
            if raw.is_empty() {
                return None;
            }
            // A bare `sofa` / `brir` reopens the file last named for it (a
            // selector, or the config); without one it stays bare, and the
            // embedded KEMAR set plays while the status says why.
            let source = match HrirSource::from_str(raw)? {
                HrirSource::Sofa(p) if p.is_empty() => {
                    HrirSource::Sofa(live.binaural.last_sofa_path.as_str().into())
                }
                HrirSource::Brir(p) if p.is_empty() => {
                    HrirSource::Brir(live.binaural.last_brir_path.as_str().into())
                }
                other => other,
            };
            remember_hrir_file(&mut live.binaural, &source);
            let canonical = hrir_selector(&source);
            live.binaural.hrir_source = source;
            Some(canonical)
        },
        // The selector, with the SOFA and BRIR files in their own keys: the
        // file in use, else the one last named, so a save while another
        // source renders keeps the file for the next time it is chosen.
        store: |render, live, _env| {
            let (selector, sofa, brir) = match &live.binaural.hrir_source {
                HrirSource::Sofa(p) if !p.is_empty() => ("sofa".to_string(), Some(p), None),
                HrirSource::Brir(p) if !p.is_empty() => ("brir".to_string(), None, Some(p)),
                other => (hrir_selector(other), None, None),
            };
            let file = |active: Option<&std::sync::Arc<str>>, last: &str| {
                active
                    .map(|p| &**p)
                    .or_else(|| (!last.is_empty()).then_some(last))
                    .map(std::path::PathBuf::from)
            };
            let bin = binaural_cfg_mut(render);
            bin.hrir_source = Some(selector);
            bin.hrtf_sofa_path = file(sofa, &live.binaural.last_sofa_path);
            bin.brir_sofa_path = file(brir, &live.binaural.last_brir_path);
        },
        // The two file keys are remembered whatever the selector says; a
        // bare "sofa" / "brir" then takes its file from its own key, and
        // falls back to the embedded KEMAR set without one.
        seed: |live, render, _env| {
            let Some(bin) = binaural_cfg(render) else {
                return;
            };
            let file =
                |path: Option<&std::path::PathBuf>| path.map(|p| p.to_string_lossy().into_owned());
            if let Some(path) = file(bin.hrtf_sofa_path.as_ref()) {
                live.binaural.last_sofa_path = path;
            }
            if let Some(path) = file(bin.brir_sofa_path.as_ref()) {
                live.binaural.last_brir_path = path;
            }
            let Some(source) = bin.hrir_source.as_deref().and_then(HrirSource::from_str) else {
                return;
            };
            let source =
                match source {
                    HrirSource::Sofa(p) if p.is_empty() => file(bin.hrtf_sofa_path.as_ref())
                        .map_or(HrirSource::SafKemar, |p| HrirSource::Sofa(p.into())),
                    HrirSource::Brir(p) if p.is_empty() => file(bin.brir_sofa_path.as_ref())
                        .map_or(HrirSource::SafKemar, |p| HrirSource::Brir(p.into())),
                    other => other,
                };
            remember_hrir_file(&mut live.binaural, &source);
            live.binaural.hrir_source = source;
        },
    }
    /// Which measured head orientations of a BRIR set are kept: `auto` follows
    /// whether head tracking is in use (an OSC address with the `osc` source,
    /// or a helper source); `on` keeps every one, `off` only the front one.
    brir_head_tracking: Str = "auto" => {
        live: (brir_tracking_text),
        config: (binaural_cfg / binaural_cfg_mut . brir_head_tracking),
        save: joint,
        kind: OptionKind::Enum(&["auto", "on", "off"]),
        flags: OptionFlags::NONE,
        group: Some(&BRIR),
        i18n: "binaural.brirHeadTracking",
        help: Some("help.binaural.brirHeadTracking"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_BRIR_HEAD_TRACKING),
        // A client may also send a boolean, which forces one or the other.
        set: |live, raw, _env| {
            let value = match raw {
                RawOptionValue::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "auto" => None,
                    "on" | "true" | "all" => Some(true),
                    "off" | "false" | "front" => Some(false),
                    _ => return None,
                },
                other => Some(raw_bool(other)?),
            };
            live.binaural.brir.head_tracking = value;
            Some(brir_tracking_text(live))
        },
        // The file holds a boolean, absent for `auto`.
        store: |render, live, _env| {
            binaural_cfg_mut(render).brir_head_tracking = live.binaural.brir.head_tracking;
        },
        seed: |live, render, _env| {
            if let Some(forced) = binaural_cfg(render).and_then(|b| b.brir_head_tracking) {
                live.binaural.brir.head_tracking = Some(forced);
            }
        },
    }
    /// The early reflections: off, for a dry headphone output, unless asked for.
    reflections_enabled: Bool = false => {
        live: binaural.reflections.enabled,
        config: (reflections_cfg / reflections_cfg_mut . enabled),
        save: always,
        kind: OptionKind::Bool,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.earlyReflections",
        help: Some("help.binaural.earlyReflections"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REFLECTIONS_ENABLED),
    }
    /// Their level, any value bounded to 0–1.
    reflections_level: Float = 0.5 => {
        live: binaural.reflections.level,
        config: (reflections_cfg / reflections_cfg_mut . level),
        save: always,
        kind: UNIT_LEVEL_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.reflectionLevel",
        help: Some("help.binaural.reflectionLevel"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REFLECTIONS_LEVEL),
    }
    /// The high-frequency cutoff of the walls, in hertz.
    reflections_wall_cutoff_hz: Float = 6000.0 => {
        live: binaural.reflections.wall_cutoff_hz,
        config: (reflections_cfg / reflections_cfg_mut . wall_cutoff_hz),
        save: always,
        kind: WALL_CUTOFF_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.wallDamping",
        help: Some("help.binaural.wallDamping"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REFLECTIONS_WALL_CUTOFF),
    }
    /// The listening room's width, in metres: positive.
    reflections_room_width_m: Float = 4.0 => {
        live: (binaural.reflections.room_size_m[0]),
        config: (reflections_cfg / reflections_cfg_mut . room_width_m),
        save: always,
        accept: positive,
        kind: REFLECTION_ROOM_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.roomWidth",
        help: Some("help.binaural.room"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_WIDTH),
    }
    /// Its depth: positive.
    reflections_room_depth_m: Float = 5.0 => {
        live: (binaural.reflections.room_size_m[1]),
        config: (reflections_cfg / reflections_cfg_mut . room_depth_m),
        save: always,
        accept: positive,
        kind: REFLECTION_ROOM_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.roomDepth",
        help: Some("help.binaural.room"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_DEPTH),
    }
    /// Its height: positive.
    reflections_room_height_m: Float = 2.7 => {
        live: (binaural.reflections.room_size_m[2]),
        config: (reflections_cfg / reflections_cfg_mut . room_height_m),
        save: always,
        accept: positive,
        kind: REFLECTION_ROOM_KIND,
        flags: OptionFlags::NONE,
        group: None,
        i18n: "binaural.roomHeight",
        help: Some("help.binaural.room"),
        alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_HEIGHT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn parse(yaml: &str) -> RenderConfig {
        serde_yaml_ng::from_str::<Config>(yaml)
            .expect("config parses")
            .render
            .expect("render section")
    }

    /// A declared key is read into `options`, an alias of an enum value
    /// included, and never spills into `extra`, which still takes the keys
    /// nothing declares.
    #[test]
    fn declared_keys_land_in_options_and_unknown_keys_in_extra() {
        let render = parse(
            "render:\n  dialogue_gain_db: -3\n  drc_mode: Light\n  ramp_mode: per_frame\n  \
             surround_placement: rear\n  sample_ramp_stride: 4\n  not_an_option: 1\n",
        );
        assert_eq!(render.options.dialogue_gain_db, Some(-3.0));
        assert_eq!(render.options.drc_mode.as_deref(), Some("Light"));
        assert_eq!(render.options.ramp_mode, Some(RampMode::Frame));
        assert_eq!(
            render.options.surround_placement,
            Some(SurroundPlacement::Back)
        );
        assert_eq!(render.options.sample_ramp_stride, Some(4));
        let extra: Vec<_> = render.extra.keys().filter_map(|k| k.as_str()).collect();
        assert_eq!(extra, ["not_an_option"]);
    }

    /// The default ramp is per sample, the mode that has been listened to.
    /// `frame` was the default once; choosing it now has to be explicit, so it
    /// is saved.
    #[test]
    fn the_default_ramp_is_per_sample_and_frame_is_saved() {
        assert_eq!(defaults::ramp_mode, RampMode::Sample);
        let mut render = RenderConfig::default();
        store::ramp_mode(&mut render, RampMode::Frame);
        let yaml = serde_yaml_ng::to_string(&render).unwrap();
        assert!(yaml.contains("ramp_mode: frame"), "{yaml}");
    }

    /// A save writes each declared key under its own name, in its canonical
    /// spelling, and leaves out the ones at their default.
    #[test]
    fn a_declared_key_is_saved_canonically_and_omitted_at_its_default() {
        let mut render = RenderConfig::default();
        store::ramp_mode(&mut render, RampMode::Interp);
        store::surround_placement(&mut render, SurroundPlacement::Back);
        store::drc_weight(&mut render, 0.123_456_78);
        store::dialogue_gain_db(&mut render, defaults::dialogue_gain_db);
        store::assume_dialogue_level(&mut render, true);
        store::assumed_dialogue_level_db(&mut render, -24.0);
        let yaml = serde_yaml_ng::to_string(&render).unwrap();
        assert!(yaml.contains("ramp_mode: interp"), "{yaml}");
        assert!(yaml.contains("surround_placement: back"), "{yaml}");
        assert!(yaml.contains("drc_weight: 0.123457"), "{yaml}");
        assert!(!yaml.contains("dialogue_gain_db"), "{yaml}");
        assert!(yaml.contains("assume_dialogue_level: true"), "{yaml}");
        assert!(yaml.contains("assumed_dialogue_level_db: -24"), "{yaml}");
        let reread: RenderConfig = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(reread.options, render.options);
    }

    /// A declared key given twice fails the section, whatever the first
    /// occurrence held (a value, `null`, an enum value this build does not
    /// know), as the derived reading did before the options were declared.
    #[test]
    fn a_declared_key_given_twice_is_refused() {
        for yaml in [
            "render:\n  auto_gain: false\n  auto_gain: true\n",
            "render:\n  auto_gain: null\n  auto_gain: true\n",
            "render:\n  crossover_type: brickwall\n  crossover_type: fir\n",
            "render:\n  dialogue_gain_db: -3\n  master_gain: 0\n  dialogue_gain_db: 2\n",
        ] {
            let err = serde_yaml_ng::from_str::<Config>(yaml)
                .expect_err(&format!("accepted a repeated key: {yaml}"));
            assert!(err.to_string().contains("duplicate field"), "{yaml}: {err}");
        }
    }
}

#[cfg(test)]
mod nested_tests {
    //! The `@nested` form, proven on every layer (schema, client write, read,
    //! save, seed):
    //!
    //! * the registry's folded rows behave as the hand-written rows they
    //!   replaced, kept here as they were (`replaced`);
    //! * a save mode no folded row uses with a float of a section is proven by
    //!   a row declared here under test (`sparse`).

    use super::*;
    use crate::options::{
        LIVE_OPTIONS, SeedNotes, reset_live_to_defaults, schema_entry, seed_live_from_config,
        with_raw_of,
    };

    /// A float of a section, absent at its default (no registry row saves this
    /// way: proven on its own below).
    mod sparse {
        use super::*;

        declared_options! { @nested
            reverb_size: Float = 1.0 => {
                live: binaural.reverb.size,
                config: (reverb_cfg / reverb_cfg_mut . size),
                save: unless_default,
                accept: positive,
                kind: REVERB_SIZE_KIND,
                flags: OptionFlags::NONE,
                group: None,
                i18n: "binaural.reverbSize",
                help: Some("help.binaural.reverbSize"),
                alias: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_SIZE),
            }
        }
    }

    /// The registry rows the folded ones replaced, as they were written by
    /// hand (`options.rs`, before the fold): what the folded rows are proven
    /// against.
    mod replaced {
        use super::*;

        /// A string value parsed by the type's own `FromStr`, which accepts its
        /// aliases (`euclidean`, `cube`, …); the setters report the
        /// canonical `Display` spelling back.
        fn raw_parse<T: std::str::FromStr>(raw: &RawOptionValue) -> Option<T> {
            raw_str(raw)?.parse().ok()
        }

        /// A config string parsed the same way; `None` when absent or invalid.
        fn config_parse<T: std::str::FromStr>(value: Option<&str>) -> Option<T> {
            value?.parse().ok()
        }

        fn any_value(_: f32) -> bool {
            true
        }

        fn brir_head_tracking_str(value: Option<bool>) -> &'static str {
            match value {
                None => "auto",
                Some(true) => "on",
                Some(false) => "off",
            }
        }

        pub(super) const ROWS: &[OptionSpec] = &[
            OptionSpec {
                key: "reverb_enabled",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(false),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.lateReverb",
                help_i18n_key: Some("help.binaural.lateReverb"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REVERB_ENABLED,
                ),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.binaural.reverb.enabled = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.binaural.reverb.enabled.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).enabled = Some(live.binaural.reverb.enabled);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.enabled) {
                        live.binaural.reverb.enabled = v;
                    }
                },
            },
            OptionSpec {
                key: "reverb_level",
                kind: UNIT_LEVEL_KIND,
                default: OptionDefault::Float(0.25),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.reverbLevel",
                help_i18n_key: Some("help.binaural.reverbLevel"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_LEVEL),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, UNIT_LEVEL_KIND, any_value)?;
                    live.binaural.reverb.level = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reverb.level.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).level = Some(live.binaural.reverb.level);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.level)
                        && v.is_finite()
                        && true
                    {
                        live.binaural.reverb.level = v.clamp(0.0, 1.0);
                    }
                },
            },
            OptionSpec {
                key: "reverb_rt60_s",
                kind: RT60_KIND,
                default: OptionDefault::Float(0.35),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.rt60",
                help_i18n_key: Some("help.binaural.rt60"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_RT60),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, RT60_KIND, positive)?;
                    live.binaural.reverb.rt60_s = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reverb.rt60_s.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).rt60_s = Some(live.binaural.reverb.rt60_s);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.rt60_s)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reverb.rt60_s = v.clamp(0.1, 3.0);
                    }
                },
            },
            OptionSpec {
                key: "reverb_predelay_ms",
                kind: PREDELAY_KIND,
                default: OptionDefault::Float(20.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.reverbPredelay",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REVERB_PREDELAY,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, PREDELAY_KIND, non_negative)?;
                    live.binaural.reverb.predelay_ms = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reverb.predelay_ms.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).predelay_ms = Some(live.binaural.reverb.predelay_ms);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.predelay_ms)
                        && v.is_finite()
                        && v >= 0.0
                    {
                        live.binaural.reverb.predelay_ms = v.clamp(0.0, 100.0);
                    }
                },
            },
            OptionSpec {
                key: "reverb_size",
                kind: REVERB_SIZE_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.reverbSize",
                help_i18n_key: Some("help.binaural.reverbSize"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_REVERB_SIZE),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, REVERB_SIZE_KIND, positive)?;
                    live.binaural.reverb.size = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reverb.size.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).size = Some(live.binaural.reverb.size);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.size)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reverb.size = v.clamp(
                            crate::binaural::reverb::SIZE_MIN,
                            crate::binaural::reverb::SIZE_MAX,
                        );
                    }
                },
            },
            OptionSpec {
                key: "reverb_rt60_low_ratio",
                kind: RT60_RATIO_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.reverbBassDecay",
                help_i18n_key: Some("help.binaural.reverbBassDecay"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REVERB_RT60_LOW_RATIO,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, RT60_RATIO_KIND, positive)?;
                    live.binaural.reverb.rt60_low_ratio = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reverb.rt60_low_ratio.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).rt60_low_ratio =
                        Some(live.binaural.reverb.rt60_low_ratio);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.rt60_low_ratio)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reverb.rt60_low_ratio = v.clamp(
                            crate::binaural::reverb::RT60_RATIO_MIN,
                            crate::binaural::reverb::RT60_RATIO_MAX,
                        );
                    }
                },
            },
            OptionSpec {
                key: "reverb_rt60_high_ratio",
                kind: RT60_RATIO_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.reverbTrebleDecay",
                help_i18n_key: Some("help.binaural.reverbTrebleDecay"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REVERB_RT60_HIGH_RATIO,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, RT60_RATIO_KIND, positive)?;
                    live.binaural.reverb.rt60_high_ratio = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reverb.rt60_high_ratio.into(),
                config_store: |render, live, _env| {
                    reverb_cfg_mut(render).rt60_high_ratio =
                        Some(live.binaural.reverb.rt60_high_ratio);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reverb_cfg(render).and_then(|r| r.rt60_high_ratio)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reverb.rt60_high_ratio = v.clamp(
                            crate::binaural::reverb::RT60_RATIO_MIN,
                            crate::binaural::reverb::RT60_RATIO_MAX,
                        );
                    }
                },
            },
            OptionSpec {
                key: "brir_max_length_s",
                kind: BRIR_MAX_LENGTH_KIND,
                default: OptionDefault::Float(2.0),
                flags: OptionFlags::NONE,
                group: Some(&BRIR),
                i18n_key: "binaural.brirMaxLength",
                help_i18n_key: Some("help.binaural.brirMaxLength"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_BRIR_MAX_LENGTH,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, BRIR_MAX_LENGTH_KIND, non_negative)?;
                    live.binaural.brir.max_length_s = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.brir.max_length_s.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).brir_max_length_s =
                        Some(live.binaural.brir.max_length_s);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.brir_max_length_s)
                        && v.is_finite()
                        && v >= 0.0
                    {
                        live.binaural.brir.max_length_s = v;
                    }
                },
            },
            OptionSpec {
                key: "brir_tail_floor_db",
                kind: BRIR_TAIL_FLOOR_KIND,
                default: OptionDefault::Float(60.0),
                flags: OptionFlags::NONE,
                group: Some(&BRIR),
                i18n_key: "binaural.brirTailFloor",
                help_i18n_key: Some("help.binaural.brirTailFloor"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_BRIR_TAIL_FLOOR,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, BRIR_TAIL_FLOOR_KIND, positive)?;
                    live.binaural.brir.tail_floor_db = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.brir.tail_floor_db.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).brir_tail_floor_db =
                        Some(live.binaural.brir.tail_floor_db);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.brir_tail_floor_db)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.brir.tail_floor_db = v.clamp(20.0, 120.0);
                    }
                },
            },
            OptionSpec {
                key: "brir_room_level_db",
                kind: BRIR_ROOM_LEVEL_KIND,
                default: OptionDefault::Float(0.0),
                flags: OptionFlags::NONE,
                group: Some(&BRIR),
                i18n_key: "binaural.brirRoomLevel",
                help_i18n_key: Some("help.binaural.brirRoomLevel"),
                legacy_control_addr: LegacyAddr::None,
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, BRIR_ROOM_LEVEL_KIND, any_value)?;
                    live.binaural.brir.room_level_db = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.brir.room_level_db.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).brir_room_level_db =
                        Some(live.binaural.brir.room_level_db);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.brir_room_level_db)
                        && v.is_finite()
                    {
                        live.binaural.brir.room_level_db = v.clamp(-30.0, 6.0);
                    }
                },
            },
            OptionSpec {
                key: "binaural_unit_scale_m",
                kind: UNIT_SCALE_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.distanceScale",
                help_i18n_key: Some("help.binaural.distanceScale"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_UNIT_SCALE),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, UNIT_SCALE_KIND, positive)?;
                    live.binaural.unit_scale_m = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.unit_scale_m.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).unit_scale_m = Some(live.binaural.unit_scale_m);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.unit_scale_m)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.unit_scale_m = v;
                    }
                },
            },
            OptionSpec {
                key: "binaural_head_radius_m",
                kind: HEAD_RADIUS_KIND,
                default: OptionDefault::Float(crate::binaural::itd::DEFAULT_HEAD_RADIUS_M),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.headRadius",
                help_i18n_key: Some("help.binaural.headRadius"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_HEAD_RADIUS),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, HEAD_RADIUS_KIND, positive)?;
                    live.binaural.head_radius_m = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.head_radius_m.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).head_radius_m = Some(live.binaural.head_radius_m);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.head_radius_m)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.head_radius_m = v.clamp(0.05, 0.15);
                    }
                },
            },
            OptionSpec {
                key: "binaural_air_absorption",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(true),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.airAbsorption",
                help_i18n_key: Some("help.binaural.airAbsorption"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_AIR_ABSORPTION,
                ),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.binaural.air_absorption = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.binaural.air_absorption.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).air_absorption = Some(live.binaural.air_absorption);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.air_absorption) {
                        live.binaural.air_absorption = v;
                    }
                },
            },
            OptionSpec {
                key: "binaural_diffuse_field_eq",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(crate::live_params::DEFAULT_DIFFUSE_FIELD_EQ),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.diffuseFieldEq",
                help_i18n_key: Some("help.binaural.diffuseFieldEq"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_DIFFUSE_FIELD_EQ,
                ),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.binaural.diffuse_field_eq = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.binaural.diffuse_field_eq.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).diffuse_field_eq =
                        Some(live.binaural.diffuse_field_eq);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.diffuse_field_eq) {
                        live.binaural.diffuse_field_eq = v;
                    }
                },
            },
            OptionSpec {
                key: "binaural_sphere_coordinates",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(false),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.sphereCoordinates",
                help_i18n_key: Some("help.binaural.sphereCoordinates"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_SPHERE_COORDINATES,
                ),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.binaural.sphere_coordinates = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.binaural.sphere_coordinates.into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).sphere_coordinates =
                        Some(live.binaural.sphere_coordinates);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.sphere_coordinates) {
                        live.binaural.sphere_coordinates = v;
                    }
                },
            },
            OptionSpec {
                key: "room_ratio",
                kind: ROOM_RATIO_KIND,
                default: OptionDefault::FloatArray(&[1.0, 2.0, 1.0]),
                flags: OptionFlags::NONE,
                group: Some(&ROOM),
                i18n_key: "room.summary.ratio",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO),
                set: |live, raw, _env| {
                    let ratio = raw_floats::<3>(raw, ROOM_RATIO_KIND)?;
                    live.room_ratio = ratio;
                    Some(format!("{},{},{}", ratio[0], ratio[1], ratio[2]))
                },
                get_json: |live| live.room_ratio.as_slice().into(),
                // The whole room, rear and lower included: written against the
                // scale the section stores, so once.
                config_store: |render, live, _env| {
                    crate::config_fields::room::store(
                        render,
                        live.room_ratio,
                        live.room_ratio_rear,
                        live.room_ratio_lower,
                    )
                },
                // Seeded as configured, exactly as the renderer build reads it
                // (`config_fields::room::parse`, which bounds every ratio as a client
                // write is bounded). The same holds for the other room rows.
                config_seed: |live, render, _env| {
                    if let Some(room) = configured_room(render) {
                        live.room_ratio = room.ratio;
                    }
                },
            },
            OptionSpec {
                key: "room_ratio_rear",
                kind: ROOM_EXTENT_KIND,
                default: OptionDefault::Float(2.0),
                flags: OptionFlags::NONE,
                group: Some(&ROOM),
                i18n_key: "room.axis.rear",
                help_i18n_key: Some("help.room.rear"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO_REAR),
                set: |live, raw, _env| {
                    let v = raw_float(raw, ROOM_EXTENT_KIND)?;
                    live.room_ratio_rear = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.room_ratio_rear.into(),
                // Stored with the whole room by `room_ratio`'s row.
                config_store: |_render, _live, _env| {},
                // An absent rear follows the configured length (`room::parse`).
                config_seed: |live, render, _env| {
                    if let Some(room) = configured_room(render) {
                        live.room_ratio_rear = room.rear;
                    }
                },
            },
            OptionSpec {
                key: "room_ratio_lower",
                kind: ROOM_EXTENT_KIND,
                default: OptionDefault::Float(crate::config_fields::room::DEFAULT_LOWER),
                flags: OptionFlags::NONE,
                group: Some(&ROOM),
                i18n_key: "room.axis.lower",
                help_i18n_key: Some("help.room.lower"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_ROOM_RATIO_LOWER),
                set: |live, raw, _env| {
                    let v = raw_float(raw, ROOM_EXTENT_KIND)?;
                    live.room_ratio_lower = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.room_ratio_lower.into(),
                // Stored with the whole room by `room_ratio`'s row.
                config_store: |_render, _live, _env| {},
                config_seed: |live, render, _env| {
                    if let Some(room) = configured_room(render) {
                        live.room_ratio_lower = room.lower;
                    }
                },
            },
            OptionSpec {
                key: "room_ratio_center_blend",
                kind: ROOM_CENTER_BLEND_KIND,
                default: OptionDefault::Float(crate::config_fields::room::DEFAULT_CENTER_BLEND),
                flags: OptionFlags::NONE,
                group: Some(&ROOM),
                i18n_key: "room.centerBlend",
                help_i18n_key: Some("help.room.centerBlend"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_ROOM_RATIO_CENTER_BLEND,
                ),
                set: |live, raw, _env| {
                    let v = raw_float(raw, ROOM_CENTER_BLEND_KIND)?;
                    live.room_ratio_center_blend = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.room_ratio_center_blend.into(),
                config_store: |render, live, _env| {
                    crate::config_fields::room::store_center_blend(
                        render,
                        live.room_ratio_center_blend,
                    )
                },
                config_seed: |live, render, _env| {
                    if let Some(room) = configured_room(render) {
                        live.room_ratio_center_blend = room.center_blend;
                    }
                },
            },
            OptionSpec {
                key: "vbap_distance_model",
                kind: OptionKind::Enum(DISTANCE_MODELS),
                default: OptionDefault::Str("none"),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_MODEL),
                i18n_key: "distance.model",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_DISTANCE_MODEL),
                set: |live, raw, _env| {
                    let model: crate::spatial_vbap::DistanceModel = raw_parse(raw)?;
                    live.distance_model = model;
                    Some(model.to_string())
                },
                get_json: |live| live.distance_model.to_string().into(),
                config_store: |render, live, _env| {
                    let model = live.distance_model.to_string();
                    render.vbap_distance_model = (model != "none").then_some(model);
                },
                // A malformed model fails the renderer build and the profile switch
                // before any seed runs; here it is left alone.
                config_seed: |live, render, _env| {
                    if let Some(model) = config_parse(render.vbap_distance_model.clone().as_deref())
                    {
                        live.distance_model = model;
                    }
                },
            },
            OptionSpec {
                key: "distance_model_metric",
                kind: OptionKind::Enum(DISTANCE_METRICS),
                default: OptionDefault::Str("spherical"),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_MODEL),
                i18n_key: "distance.metric",
                help_i18n_key: Some("help.distanceModel.metric"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_DISTANCE_MODEL_METRIC),
                set: |live, raw, _env| {
                    let metric: crate::spatial_vbap::DistanceMetric = raw_parse(raw)?;
                    live.distance_model_metric = metric;
                    Some(metric.to_string())
                },
                get_json: |live| live.distance_model_metric.to_string().into(),
                config_store: |render, live, _env| {
                    render.distance_model_metric = (live.distance_model_metric
                        != crate::spatial_vbap::DistanceMetric::default())
                    .then(|| live.distance_model_metric.to_string());
                },
                config_seed: |live, render, _env| {
                    if let Some(metric) = config_parse(render.distance_model_metric.as_deref()) {
                        live.distance_model_metric = metric;
                    }
                },
            },
            OptionSpec {
                key: "distance_diffuse",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(false),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_DIFFUSE),
                i18n_key: "distance.enable",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
                    tail: "enabled",
                },
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.use_distance_diffuse = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.use_distance_diffuse.into(),
                config_store: |render, live, _env| {
                    render.distance_diffuse = live
                        .use_distance_diffuse
                        .then_some(live.use_distance_diffuse);
                },
                config_seed: |live, render, _env| {
                    if let Some(enabled) = render.distance_diffuse {
                        live.use_distance_diffuse = enabled;
                    }
                },
            },
            OptionSpec {
                key: "distance_diffuse_threshold",
                kind: DISTANCE_DIFFUSE_THRESHOLD_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_DIFFUSE),
                i18n_key: "distance.threshold",
                help_i18n_key: Some("help.distanceDiffuse.threshold"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
                    tail: "threshold",
                },
                set: |live, raw, _env| {
                    let v = raw_float(raw, DISTANCE_DIFFUSE_THRESHOLD_KIND)?;
                    live.distance_diffuse_threshold = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.distance_diffuse_threshold.into(),
                config_store: |render, live, _env| {
                    let v = live.distance_diffuse_threshold;
                    render.distance_diffuse_threshold = if (v - 1.0).abs() < 1e-4 {
                        None
                    } else {
                        Some(v)
                    };
                },
                // Seeded as configured, as the renderer build reads it.
                config_seed: |live, render, _env| {
                    if let Some(v) = render.distance_diffuse_threshold {
                        live.distance_diffuse_threshold = v;
                    }
                },
            },
            OptionSpec {
                key: "distance_diffuse_curve",
                kind: DISTANCE_DIFFUSE_CURVE_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_DIFFUSE),
                i18n_key: "distance.curve",
                help_i18n_key: Some("help.distanceDiffuse.curve"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
                    tail: "curve",
                },
                set: |live, raw, _env| {
                    let v = raw_float(raw, DISTANCE_DIFFUSE_CURVE_KIND)?;
                    live.distance_diffuse_curve = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.distance_diffuse_curve.into(),
                config_store: |render, live, _env| {
                    let v = live.distance_diffuse_curve;
                    render.distance_diffuse_curve = if (v - 1.0).abs() < 1e-4 {
                        None
                    } else {
                        Some(v)
                    };
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = render.distance_diffuse_curve {
                        live.distance_diffuse_curve = v;
                    }
                },
            },
            OptionSpec {
                key: "distance_diffuse_metric",
                kind: OptionKind::Enum(DISTANCE_METRICS),
                default: OptionDefault::Str("spherical"),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_DIFFUSE),
                i18n_key: "distance.metric",
                help_i18n_key: Some("help.distanceDiffuse.metric"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
                    tail: "metric",
                },
                set: |live, raw, _env| {
                    let metric: crate::spatial_vbap::DistanceMetric = raw_parse(raw)?;
                    live.distance_diffuse_metric = metric;
                    Some(metric.to_string())
                },
                get_json: |live| live.distance_diffuse_metric.to_string().into(),
                config_store: |render, live, _env| {
                    render.distance_diffuse_metric = (live.distance_diffuse_metric
                        != crate::spatial_vbap::DistanceMetric::default())
                    .then(|| live.distance_diffuse_metric.to_string());
                },
                config_seed: |live, render, _env| {
                    if let Some(metric) = config_parse(render.distance_diffuse_metric.as_deref()) {
                        live.distance_diffuse_metric = metric;
                    }
                },
            },
            OptionSpec {
                key: "distance_diffuse_mirror_axes",
                kind: OptionKind::Enum(MIRROR_AXES),
                default: OptionDefault::Str("xy"),
                flags: OptionFlags::NONE,
                group: Some(&DISTANCE_DIFFUSE),
                i18n_key: "distance.mirrorAxes",
                help_i18n_key: Some("help.distanceDiffuse.mirrorAxes"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_DISTANCE_DIFFUSE_PREFIX,
                    tail: "mirror_axes",
                },
                set: |live, raw, _env| {
                    let axes: crate::spatial_vbap::MirrorAxes = raw_parse(raw)?;
                    live.distance_diffuse_mirror_axes = axes;
                    Some(axes.to_string())
                },
                get_json: |live| live.distance_diffuse_mirror_axes.to_string().into(),
                config_store: |render, live, _env| {
                    render.distance_diffuse_mirror_axes = (live.distance_diffuse_mirror_axes
                        != crate::spatial_vbap::MirrorAxes::default())
                    .then(|| live.distance_diffuse_mirror_axes.to_string());
                },
                config_seed: |live, render, _env| {
                    if let Some(axes) = config_parse(render.distance_diffuse_mirror_axes.as_deref())
                    {
                        live.distance_diffuse_mirror_axes = axes;
                    }
                },
            },
            OptionSpec {
                key: "hrir_update_lattice",
                kind: OptionKind::Enum(&["exact", "fine", "balanced", "coarse"]),
                default: OptionDefault::Str("exact"),
                // No REPLAN: the lattice only gates a per-block cache in the binaural
                // stage, it does not change any synthesized-object topology.
                flags: OptionFlags::NONE,
                group: Some(&HRIR_SOURCE),
                i18n_key: "binaural.hrirUpdateLatticeLabel",
                help_i18n_key: Some("help.hrirUpdateLattice"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_HRIR_UPDATE_LATTICE,
                ),
                set: |live, raw, _env| {
                    let lattice = HrirUpdateLattice::from_str(raw_str(raw)?)?;
                    live.binaural.hrir_update_lattice = lattice;
                    Some(lattice.as_str().to_string())
                },
                get_json: |live| live.binaural.hrir_update_lattice.as_str().into(),
                config_store: |render, live, _env| {
                    let value = live.binaural.hrir_update_lattice;
                    let stored =
                        (value != HrirUpdateLattice::Exact).then(|| value.as_str().to_string());
                    if stored.is_none() && render.binaural.is_none() {
                        return;
                    }
                    binaural_cfg_mut(render).hrir_update_lattice = stored;
                },
                config_seed: |live, render, _env| {
                    if let Some(lattice) = binaural_cfg(render)
                        .and_then(|b| b.hrir_update_lattice.as_deref())
                        .and_then(HrirUpdateLattice::from_str)
                    {
                        live.binaural.hrir_update_lattice = lattice;
                    }
                },
            },
            OptionSpec {
                key: "evaluation_grid",
                kind: OptionKind::Enum(crate::evaluation_grid::EVALUATION_GRID_SOURCES),
                default: OptionDefault::Str("bridge"),
                flags: OptionFlags::NONE,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.grid.followBridge",
                help_i18n_key: Some("help.eval.gridSource"),
                legacy_control_addr: LegacyAddr::None,
                // Following the bridge takes its hint; forcing the grid starts from
                // the table in force (the installed one, not one being built), so
                // nothing moves until it is edited.
                set: |live, raw, env| {
                    use crate::evaluation_grid::{EvaluationGrid, EvaluationGridSource};
                    let source = EvaluationGridSource::parse(raw_str(raw)?)?;
                    if source != live.evaluation.source {
                        live.evaluation.source = source;
                        let grid = match source {
                            EvaluationGridSource::Bridge => live.evaluation.bridge_hint,
                            EvaluationGridSource::Custom => {
                                Some(env.installed_grid().unwrap_or_else(|| {
                                    EvaluationGrid::of_live(live, env.preferred_evaluation_mode())
                                }))
                            }
                        };
                        if let Some(grid) = grid {
                            grid.apply(live);
                        }
                    }
                    Some(source.as_str().to_string())
                },
                get_json: |live| live.evaluation.source.as_str().into(),
                // Always written: a config this build saved is never migrated again.
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.evaluation_grid = Some(live.evaluation.source.as_str().to_string());
                },
                config_seed: |live, render, _env| {
                    live.evaluation.source =
                        crate::evaluation_grid::resolve_config(render, live.evaluation.bridge_hint)
                            .source;
                },
            },
            OptionSpec {
                key: "render_evaluation_mode",
                kind: OptionKind::Enum(EVALUATION_MODES),
                default: OptionDefault::Str("auto"),
                flags: OptionFlags::BRIDGE_GRID,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.title",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_RENDER_EVALUATION_MODE,
                ),
                set: |live, raw, _env| {
                    let mode = crate::live_params::LiveEvaluationMode::from_str(raw_str(raw)?)?;
                    // A forced grid has a concrete mode: `auto` would make it
                    // depend on the bridge again.
                    if mode == crate::live_params::LiveEvaluationMode::Auto && grid_is_forced(live)
                    {
                        return None;
                    }
                    live.set_evaluation_mode(mode);
                    Some(mode.as_str().to_string())
                },
                get_json: |live| live.requested_evaluation_mode().as_str().into(),
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.render_evaluation_mode = match live.requested_evaluation_mode() {
                        _ if !grid_is_forced(live) => None,
                        crate::live_params::LiveEvaluationMode::Auto => None,
                        other => Some(other.as_str().to_string()),
                    };
                },
                config_seed: |live, render, env| {
                    if let Some(grid) = seeded_grid(live, render, env) {
                        live.set_evaluation_mode(grid.mode);
                    } else if let Some(mode) = render
                        .render_evaluation_mode
                        .as_deref()
                        .and_then(crate::live_params::LiveEvaluationMode::from_str)
                    {
                        live.set_evaluation_mode(mode);
                    }
                },
            },
            OptionSpec {
                key: "evaluation_object_size_intervals",
                kind: OBJECT_SIZE_INTERVALS_KIND,
                default: OptionDefault::Int(0),
                flags: OptionFlags::NONE,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.objectSizeIntervals",
                help_i18n_key: Some("help.eval.objectSizeIntervals"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_RENDER_EVALUATION_OBJECT_SIZE_INTERVALS,
                ),
                set: |live, raw, _env| {
                    let intervals = raw_int(raw, OBJECT_SIZE_INTERVALS_KIND)?;
                    live.evaluation.object_size_intervals = intervals as usize;
                    Some(intervals.to_string())
                },
                get_json: |live| live.evaluation.object_size_intervals.into(),
                // 0 is the default and stays out of the file.
                config_store: |render, live, _env| {
                    render.evaluation_object_size_intervals =
                        (live.evaluation.object_size_intervals > 0)
                            .then_some(live.evaluation.object_size_intervals);
                },
                config_seed: |live, render, _env| {
                    if let Some(intervals) = render.evaluation_object_size_intervals {
                        live.evaluation.object_size_intervals = intervals;
                    }
                },
            },
            OptionSpec {
                key: "evaluation_cartesian_x_size",
                kind: GRID_CELLS_KIND,
                default: OptionDefault::Build,
                flags: OptionFlags::BRIDGE_GRID,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.cartesian.xSize",
                help_i18n_key: Some("help.eval.cartesianGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
                    tail: "x_size",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_KIND)?;
                    live.evaluation.cartesian.x_size = cells as usize;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.cartesian.x_size.into(),
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.evaluation_cartesian_x_size =
                        grid_is_forced(live).then_some(live.evaluation.cartesian.x_size.max(1));
                },
                // The grid the config says (see `seeded_grid`), else only a pinned
                // size: otherwise the build's stays.
                config_seed: |live, render, env| {
                    if let Some(grid) = seeded_grid(live, render, env) {
                        live.evaluation.cartesian.x_size = grid.cartesian.x_size;
                    } else if let Some(cells) = render.evaluation_cartesian_x_size {
                        live.evaluation.cartesian.x_size = cells.max(1);
                    }
                },
            },
            OptionSpec {
                key: "evaluation_cartesian_y_size",
                kind: GRID_CELLS_KIND,
                default: OptionDefault::Build,
                flags: OptionFlags::BRIDGE_GRID,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.cartesian.ySize",
                help_i18n_key: Some("help.eval.cartesianGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
                    tail: "y_size",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_KIND)?;
                    live.evaluation.cartesian.y_size = cells as usize;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.cartesian.y_size.into(),
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.evaluation_cartesian_y_size =
                        grid_is_forced(live).then_some(live.evaluation.cartesian.y_size.max(1));
                },
                // The grid the config says (see `seeded_grid`), else only a pinned
                // size: otherwise the build's stays.
                config_seed: |live, render, env| {
                    if let Some(grid) = seeded_grid(live, render, env) {
                        live.evaluation.cartesian.y_size = grid.cartesian.y_size;
                    } else if let Some(cells) = render.evaluation_cartesian_y_size {
                        live.evaluation.cartesian.y_size = cells.max(1);
                    }
                },
            },
            OptionSpec {
                key: "evaluation_cartesian_z_size",
                kind: GRID_CELLS_KIND,
                default: OptionDefault::Build,
                flags: OptionFlags::BRIDGE_GRID,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.cartesian.zSize",
                help_i18n_key: Some("help.eval.cartesianGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
                    tail: "z_size",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_KIND)?;
                    live.evaluation.cartesian.z_size = cells as usize;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.cartesian.z_size.into(),
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.evaluation_cartesian_z_size =
                        grid_is_forced(live).then_some(live.evaluation.cartesian.z_size.max(1));
                },
                // The grid the config says (see `seeded_grid`), else only a pinned
                // size: otherwise the build's stays.
                config_seed: |live, render, env| {
                    if let Some(grid) = seeded_grid(live, render, env) {
                        live.evaluation.cartesian.z_size = grid.cartesian.z_size;
                    } else if let Some(cells) = render.evaluation_cartesian_z_size {
                        live.evaluation.cartesian.z_size = cells.max(1);
                    }
                },
            },
            OptionSpec {
                key: "evaluation_cartesian_z_neg_size",
                kind: GRID_CELLS_OR_NONE_KIND,
                default: OptionDefault::Build,
                flags: OptionFlags::BRIDGE_GRID,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.cartesian.zNegSize",
                help_i18n_key: Some("help.eval.cartesianGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_CARTESIAN_PREFIX,
                    tail: "z_neg_size",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_OR_NONE_KIND)?;
                    live.evaluation.cartesian.z_neg_size = cells as usize;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.cartesian.z_neg_size.into(),
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.evaluation_cartesian_z_neg_size =
                        grid_is_forced(live).then_some(live.evaluation.cartesian.z_neg_size);
                },
                // The grid the config says (see `seeded_grid`), else only a pinned
                // size: otherwise the build's stays.
                config_seed: |live, render, env| {
                    if let Some(grid) = seeded_grid(live, render, env) {
                        live.evaluation.cartesian.z_neg_size = grid.cartesian.z_neg_size;
                    } else if let Some(cells) = render.evaluation_cartesian_z_neg_size {
                        live.evaluation.cartesian.z_neg_size = cells;
                    }
                },
            },
            // Rendering below the floor: the panner keeps a position's negative z or
            // clamps it onto the floor, and the polar grid spans 180° or 90° of
            // elevation. Part of the grid a bridge hints; seeded before the polar
            // rows, which lay their grid out with it.
            OptionSpec {
                key: "vbap_allow_negative_z",
                kind: OptionKind::Bool,
                default: OptionDefault::Build,
                flags: OptionFlags::BRIDGE_GRID,
                group: Some(&NEGATIVE_Z),
                i18n_key: "evaluation.allowNegativeZ",
                help_i18n_key: Some("help.eval.allowNegativeZ"),
                legacy_control_addr: LegacyAddr::None,
                set: |live, raw, _env| {
                    let on = raw_bool(raw)?;
                    live.evaluation.allow_negative_z = on;
                    Some(bool_canonical(on))
                },
                get_json: |live| live.evaluation.allow_negative_z.into(),
                config_store: |render, live, env| {
                    // A renderer that never settled its grid against a bridge (the
                    // standby runtime) keeps the grid keys as the file has them.
                    if !env.grid_settled() {
                        return;
                    }
                    render.vbap_allow_negative_z =
                        grid_is_forced(live).then_some(live.evaluation.allow_negative_z);
                },
                config_seed: |live, render, env| {
                    if let Some(grid) = seeded_grid(live, render, env) {
                        live.evaluation.allow_negative_z = grid.allow_negative_z;
                    } else if let Some(on) = render.vbap_allow_negative_z {
                        live.evaluation.allow_negative_z = on;
                    }
                },
            },
            OptionSpec {
                key: "vbap_azimuth_resolution",
                kind: GRID_CELLS_KIND,
                default: OptionDefault::Int(360),
                flags: OptionFlags::NONE,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.polar.azimuth",
                help_i18n_key: Some("help.eval.polarGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
                    tail: "azimuth_resolution",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_KIND)?;
                    live.evaluation.polar.azimuth_values = cells as i32;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.polar.azimuth_values.into(),
                config_store: |render, live, _env| {
                    let value = live.evaluation.polar.azimuth_values.max(1);
                    render.vbap_azimuth_resolution = (!(value == 360)).then_some(value);
                },
                // Always seeded, laid out as the build lays it out.
                config_seed: |live, render, _env| {
                    live.evaluation.polar.azimuth_values =
                        configured_polar_grid(render, live).azimuth_values;
                },
            },
            OptionSpec {
                key: "vbap_elevation_resolution",
                kind: GRID_CELLS_KIND,
                default: OptionDefault::Build,
                flags: OptionFlags::NONE,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.polar.elevation",
                help_i18n_key: Some("help.eval.polarGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
                    tail: "elevation_resolution",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_KIND)?;
                    live.evaluation.polar.elevation_values = cells as i32;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.polar.elevation_values.into(),
                config_store: |render, live, _env| {
                    let value = live.evaluation.polar.elevation_values.max(1);
                    render.vbap_elevation_resolution = (!(value == 180)).then_some(value);
                },
                // Always seeded, laid out as the build lays it out.
                config_seed: |live, render, _env| {
                    live.evaluation.polar.elevation_values =
                        configured_polar_grid(render, live).elevation_values;
                },
            },
            OptionSpec {
                key: "vbap_distance_res",
                kind: GRID_CELLS_KIND,
                default: OptionDefault::Int(8),
                flags: OptionFlags::NONE,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.polar.distanceRes",
                help_i18n_key: Some("help.eval.polarGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
                    tail: "distance_res",
                },
                set: |live, raw, _env| {
                    let cells = raw_int(raw, GRID_CELLS_KIND)?;
                    live.evaluation.polar.distance_res = cells as i32;
                    Some(cells.to_string())
                },
                get_json: |live| live.evaluation.polar.distance_res.into(),
                config_store: |render, live, _env| {
                    let value = live.evaluation.polar.distance_res.max(1);
                    render.vbap_distance_res = (!(value == 8)).then_some(value);
                },
                // Always seeded, laid out as the build lays it out.
                config_seed: |live, render, _env| {
                    live.evaluation.polar.distance_res =
                        configured_polar_grid(render, live).distance_res;
                },
            },
            OptionSpec {
                key: "vbap_distance_max",
                kind: POLAR_DISTANCE_MAX_KIND,
                default: OptionDefault::Float(2.0),
                flags: OptionFlags::NONE,
                group: Some(&EVALUATION),
                i18n_key: "evaluation.polar.distanceMax",
                help_i18n_key: Some("help.eval.polarGrid"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_RENDER_EVALUATION_POLAR_PREFIX,
                    tail: "distance_max",
                },
                set: |live, raw, _env| {
                    let v = raw_float(raw, POLAR_DISTANCE_MAX_KIND)?;
                    live.evaluation.polar.distance_max = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.evaluation.polar.distance_max.into(),
                config_store: |render, live, _env| {
                    let value = live.evaluation.polar.distance_max.max(0.01);
                    render.vbap_distance_max = if (value - 2.0).abs() < 1e-4 {
                        None
                    } else {
                        Some(value)
                    };
                },
                config_seed: |live, render, _env| {
                    live.evaluation.polar.distance_max =
                        configured_polar_grid(render, live).distance_max;
                },
            },
            // Read at table-read time (nearest cell or trilinear), synced into the
            // evaluators every frame: no rebuild, so no group.
            OptionSpec {
                key: "render_evaluation_position_interpolation",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(true),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "vbap.positionInterpolation",
                help_i18n_key: Some("help.vbap.positionInterpolation"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_RENDER_EVALUATION_POSITION_INTERPOLATION,
                ),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.evaluation.position_interpolation = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.evaluation.position_interpolation.into(),
                config_store: |render, live, _env| {
                    let value = live.evaluation.position_interpolation;
                    render.render_evaluation_position_interpolation = (!(value)).then_some(value);
                },
                config_seed: |live, render, _env| {
                    if let Some(enabled) = render.render_evaluation_position_interpolation {
                        live.evaluation.position_interpolation = enabled;
                    }
                },
            },
            OptionSpec {
                key: "render_backend",
                kind: BACKENDS,
                default: OptionDefault::Str("vbap"),
                flags: OptionFlags::NONE,
                group: Some(&BACKEND),
                i18n_key: "backend.title",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_RENDER_BACKEND),
                set: |live, raw, env| {
                    let raw = raw_str(raw)?.trim();
                    if raw.is_empty() {
                        return None;
                    }
                    let id = resolve_backend(raw, env)?;
                    live.backend_id = id.clone();
                    Some(id)
                },
                get_json: |live| live.backend_id().into(),
                config_store: |render, live, _env| {
                    render.render_backend =
                        (live.backend_id() != "vbap").then(|| live.backend_id().to_string());
                },
                config_seed: |live, render, env| {
                    if let Some(id) = render
                        .render_backend
                        .as_deref()
                        .and_then(|raw| resolve_backend(raw, env))
                    {
                        live.backend_id = id;
                    }
                },
            },
            OptionSpec {
                key: "hybrid_external_backend",
                kind: BACKENDS,
                default: OptionDefault::Str("vbap"),
                flags: OptionFlags::NONE,
                group: Some(&BACKEND),
                i18n_key: "hybrid.external",
                help_i18n_key: Some("help.hybrid.external"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_HYBRID_PREFIX,
                    tail: "external_backend",
                },
                set: |live, raw, env| {
                    let id = resolve_hybrid_leg(raw_str(raw)?, env)?;
                    live.hybrid.external_backend_id = id.clone();
                    Some(id)
                },
                get_json: |live| live.hybrid.external_backend_id.as_str().into(),
                config_store: |render, live, _env| {
                    render.hybrid_external_backend = (live.hybrid.external_backend_id != "vbap")
                        .then(|| live.hybrid.external_backend_id.clone());
                },
                // Always seeded: an absent, unregistered or nested-hybrid leg falls
                // back to the default, as the construction path always did.
                config_seed: |live, render, env| {
                    live.hybrid.external_backend_id = render
                        .hybrid_external_backend
                        .clone()
                        .filter(|id| id != "hybrid" && env.has_backend(id))
                        .unwrap_or_else(|| "vbap".to_string());
                },
            },
            OptionSpec {
                key: "hybrid_internal_backend",
                kind: BACKENDS,
                default: OptionDefault::Str("barycenter"),
                flags: OptionFlags::NONE,
                group: Some(&BACKEND),
                i18n_key: "hybrid.internal",
                help_i18n_key: Some("help.hybrid.internal"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_HYBRID_PREFIX,
                    tail: "internal_backend",
                },
                set: |live, raw, env| {
                    let id = resolve_hybrid_leg(raw_str(raw)?, env)?;
                    live.hybrid.internal_backend_id = id.clone();
                    Some(id)
                },
                get_json: |live| live.hybrid.internal_backend_id.as_str().into(),
                config_store: |render, live, _env| {
                    render.hybrid_internal_backend = (live.hybrid.internal_backend_id
                        != "barycenter")
                        .then(|| live.hybrid.internal_backend_id.clone());
                },
                // Always seeded: an absent, unregistered or nested-hybrid leg falls
                // back to the default, as the construction path always did.
                config_seed: |live, render, env| {
                    live.hybrid.internal_backend_id = render
                        .hybrid_internal_backend
                        .clone()
                        .filter(|id| id != "hybrid" && env.has_backend(id))
                        .unwrap_or_else(|| "barycenter".to_string());
                },
            },
            OptionSpec {
                key: "hybrid_curve_smoothing",
                kind: HYBRID_CURVE_SMOOTHING_KIND,
                default: OptionDefault::Float(0.0),
                flags: OptionFlags::NONE,
                group: Some(&BACKEND),
                i18n_key: "hybrid.smoothing",
                help_i18n_key: Some("help.hybrid.smoothing"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_HYBRID_PREFIX,
                    tail: "curve_smoothing",
                },
                set: |live, raw, _env| {
                    let v = raw_float(raw, HYBRID_CURVE_SMOOTHING_KIND)?;
                    // The old handler's tolerance: float noise is no change. A NaN
                    // compares unequal to nothing, so it is replaced outright.
                    let current = live.hybrid.curve_smoothing;
                    if current.is_nan() || (current - v).abs() > 1e-6 {
                        live.hybrid.curve_smoothing = v;
                    }
                    Some(format!("{v}"))
                },
                get_json: |live| live.hybrid.curve_smoothing.into(),
                config_store: |render, live, _env| {
                    render.hybrid_curve_smoothing = ((live.hybrid.curve_smoothing - 0.0).abs()
                        > 1e-4)
                        .then_some(live.hybrid.curve_smoothing);
                },
                config_seed: |live, render, _env| {
                    live.hybrid.curve_smoothing = render
                        .hybrid_curve_smoothing
                        .map(|v| v.clamp(0.0, 1.0))
                        .unwrap_or(0.0);
                },
            },
            OptionSpec {
                key: "hybrid_metric",
                kind: OptionKind::Enum(DISTANCE_METRICS),
                default: OptionDefault::Str("chebyshev"),
                flags: OptionFlags::NONE,
                group: Some(&BACKEND),
                i18n_key: "distance.metric",
                help_i18n_key: Some("help.hybrid.metric"),
                legacy_control_addr: LegacyAddr::Prefixed {
                    prefix: osc_contract::CONTROL_HYBRID_PREFIX,
                    tail: "metric",
                },
                set: |live, raw, _env| {
                    let metric: crate::spatial_vbap::DistanceMetric = raw_parse(raw)?;
                    live.hybrid.metric = metric;
                    Some(metric.to_string())
                },
                get_json: |live| live.hybrid.metric.to_string().into(),
                config_store: |render, live, _env| {
                    render.hybrid_metric = (live.hybrid.metric != DistanceMetric::Chebyshev)
                        .then(|| live.hybrid.metric.to_string());
                },
                config_seed: |live, render, _env| {
                    live.hybrid.metric = config_parse(render.hybrid_metric.as_deref())
                        .unwrap_or(DistanceMetric::Chebyshev);
                },
            },
            OptionSpec {
                key: "head_tracking_smoothing",
                kind: TRACKING_SMOOTHING_KIND,
                default: OptionDefault::Float(0.2),
                flags: OptionFlags::NONE,
                group: Some(&HEAD_TRACKING),
                i18n_key: "binaural.trackSmoothing",
                help_i18n_key: Some("help.binaural.trackSmoothing"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_HEAD_TRACKING_SMOOTHING,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, TRACKING_SMOOTHING_KIND, any_value)?;
                    live.binaural.tracking.smoothing = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.tracking.smoothing.into(),
                config_store: |render, live, _env| {
                    head_tracking_cfg_mut(render).smoothing =
                        Some(live.binaural.tracking.smoothing);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = head_tracking_cfg(render).and_then(|h| h.smoothing)
                        && v.is_finite()
                        && true
                    {
                        live.binaural.tracking.smoothing = v.clamp(0.0, 0.999);
                    }
                },
            },
            OptionSpec {
                key: "head_tracking_invert",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(false),
                flags: OptionFlags::NONE,
                group: Some(&HEAD_TRACKING),
                i18n_key: "binaural.invertRotation",
                help_i18n_key: Some("help.binaural.invertRotation"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_INVERT),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.binaural.tracking.invert = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.binaural.tracking.invert.into(),
                config_store: |render, live, _env| {
                    head_tracking_cfg_mut(render).invert = Some(live.binaural.tracking.invert);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = head_tracking_cfg(render).and_then(|h| h.invert) {
                        live.binaural.tracking.invert = v;
                    }
                },
            },
            OptionSpec {
                key: "head_tracking_osc_address",
                kind: OptionKind::Str,
                default: OptionDefault::Str(""),
                flags: OptionFlags::NONE,
                group: Some(&HEAD_TRACKING),
                i18n_key: "binaural.oscAddressLabel",
                help_i18n_key: Some("help.binaural.oscAddress"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_ADDRESS),
                // Empty disables tracking with the `osc` source (a helper source
                // ignores the address).
                set: |live, raw, _env| {
                    let address = raw_str(raw)?.trim();
                    live.binaural.tracking.address = (!address.is_empty()).then(|| address.into());
                    Some(address.to_string())
                },
                get_json: |live| {
                    live.binaural
                        .tracking
                        .address
                        .as_deref()
                        .unwrap_or("")
                        .into()
                },
                config_store: |render, live, _env| {
                    head_tracking_cfg_mut(render).osc_address = live
                        .binaural
                        .tracking
                        .address
                        .as_deref()
                        .map(str::to_string);
                },
                config_seed: |live, render, _env| {
                    if let Some(address) =
                        head_tracking_cfg(render).and_then(|h| h.osc_address.as_ref())
                    {
                        live.binaural.tracking.address =
                            (!address.is_empty()).then(|| address.as_str().into());
                    }
                },
            },
            OptionSpec {
                key: "head_tracking_format",
                kind: OptionKind::Enum(&["auto", "quat", "rotvec", "euler"]),
                default: OptionDefault::Str("auto"),
                flags: OptionFlags::NONE,
                group: Some(&HEAD_TRACKING),
                i18n_key: "binaural.trackFormatLabel",
                help_i18n_key: Some("help.binaural.trackFormat"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_FORMAT),
                set: |live, raw, _env| {
                    let format =
                        crate::binaural::HeadTrackingFormat::from_str(raw_str(raw)?.trim())?;
                    live.binaural.tracking.format = format;
                    Some(format.as_str().to_string())
                },
                get_json: |live| live.binaural.tracking.format.as_str().into(),
                config_store: |render, live, _env| {
                    head_tracking_cfg_mut(render).format =
                        Some(live.binaural.tracking.format.as_str().to_string());
                },
                config_seed: |live, render, _env| {
                    if let Some(format) = head_tracking_cfg(render)
                        .and_then(|h| h.format.as_deref())
                        .and_then(crate::binaural::HeadTrackingFormat::from_str)
                    {
                        live.binaural.tracking.format = format;
                    }
                },
            },
            OptionSpec {
                key: "head_tracking_source",
                kind: OptionKind::Enum(&crate::binaural::HeadTrackingSource::ALL),
                default: OptionDefault::Str("osc"),
                flags: OptionFlags::NONE,
                group: Some(&HEAD_TRACKING),
                i18n_key: "binaural.trackSourceLabel",
                help_i18n_key: Some("help.binaural.trackSource"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_HEAD_TRACKING_SOURCE),
                set: |live, raw, _env| {
                    let source = crate::binaural::HeadTrackingSource::parse(raw_str(raw)?)?;
                    live.binaural.tracking.source = source;
                    // A choice, the default included: it replaces whatever the
                    // config held.
                    live.binaural.tracking.unknown_source_kept = false;
                    Some(source.as_str().to_string())
                },
                get_json: |live| live.binaural.tracking.source.as_str().into(),
                // Omitted at the default, except that a value this build does not
                // know (a newer build's source) is kept for as long as no source was
                // chosen: a save about something else must not lose it, while the
                // default chosen explicitly replaces it like any other source.
                config_store: |render, live, _env| {
                    let tracking = &live.binaural.tracking;
                    let ht = head_tracking_cfg_mut(render);
                    if tracking.source.uses_helper() {
                        ht.source = Some(tracking.source.as_str().to_string());
                    } else if !tracking.unknown_source_kept
                        || ht
                            .source
                            .as_deref()
                            .is_none_or(|s| crate::binaural::HeadTrackingSource::parse(s).is_some())
                    {
                        ht.source = None;
                    }
                },
                config_seed: |live, render, _env| {
                    let stored = head_tracking_cfg(render).and_then(|h| h.source.as_deref());
                    let known = stored.map(crate::binaural::HeadTrackingSource::parse);
                    live.binaural.tracking.unknown_source_kept = known == Some(None);
                    match (stored, known) {
                        (_, Some(Some(source))) => live.binaural.tracking.source = source,
                        (Some(raw), _) => log::warn!(
                            "render.binaural.head_tracking.source: unknown value '{raw}', \
                             using osc (the value is kept in the file until a source is chosen)"
                        ),
                        _ => {}
                    }
                },
            },
            OptionSpec {
                key: "head_tracking_sony_port",
                kind: SONY_PORT_KIND,
                default: OptionDefault::Int(crate::binaural::DEFAULT_SONY_PORT as i64),
                flags: OptionFlags::NONE,
                group: Some(&HEAD_TRACKING),
                i18n_key: "binaural.trackSonyPortLabel",
                help_i18n_key: Some("help.binaural.trackSonyPort"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_HEAD_TRACKING_SONY_PORT,
                ),
                set: |live, raw, _env| {
                    let port = raw_int(raw, SONY_PORT_KIND)? as u16;
                    live.binaural.tracking.sony_port = port;
                    Some(port.to_string())
                },
                get_json: |live| live.binaural.tracking.sony_port.into(),
                // Omitted at the default.
                config_store: |render, live, _env| {
                    let port = live.binaural.tracking.sony_port;
                    head_tracking_cfg_mut(render).sony_port =
                        (port != crate::binaural::DEFAULT_SONY_PORT).then_some(i64::from(port));
                },
                // Brought into the option's range like a client's value.
                config_seed: |live, render, _env| {
                    if let Some(port) = head_tracking_cfg(render).and_then(|h| h.sony_port) {
                        live.binaural.tracking.sony_port = port.clamp(1, u16::MAX as i64) as u16;
                    }
                },
            },
            OptionSpec {
                key: "binaural_ear_gains",
                kind: EAR_GAINS_KIND,
                default: OptionDefault::FloatArray(&[1.0, 1.0]),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.earGains",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::None,
                set: |live, raw, _env| {
                    let [left, right] = raw_floats::<2>(raw, EAR_GAINS_KIND)?;
                    live.binaural.ears[0].gain = left;
                    live.binaural.ears[1].gain = right;
                    Some(format!("{left},{right}"))
                },
                get_json: |live| {
                    serde_json::json!([live.binaural.ears[0].gain, live.binaural.ears[1].gain])
                },
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).ear_gains =
                        Some([live.binaural.ears[0].gain, live.binaural.ears[1].gain]);
                },
                // Each ear on its own: an out-of-range one is left alone.
                config_seed: |live, render, _env| {
                    if let Some(gains) = binaural_cfg(render).and_then(|b| b.ear_gains) {
                        for (ear, gain) in live.binaural.ears.iter_mut().zip(gains) {
                            if gain.is_finite() && (0.0..=4.0).contains(&gain) {
                                ear.gain = gain;
                            }
                        }
                    }
                },
            },
            OptionSpec {
                key: "master_gain",
                kind: MASTER_GAIN_KIND,
                default: OptionDefault::Float(1.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "master.title",
                help_i18n_key: Some("help.master.gain"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_GAIN),
                // Linear, under the rule every gain path shares
                // (`live_params::is_settable_gain`): negative or above the ceiling
                // is rejected, as `/control/realtime/master_gain` does, never
                // clamped into a level the client did not ask for.
                set: |live, raw, _env| {
                    let gain =
                        raw_float_if(raw, MASTER_GAIN_KIND, crate::live_params::is_settable_gain)?;
                    live.master_gain = gain;
                    Some(format!("{gain}"))
                },
                get_json: |live| live.master_gain.into(),
                // The file stores decibels.
                config_store: |render, live, _env| {
                    let db = 20.0_f32 * live.master_gain.log10();
                    let at_default = db.abs() <= 0.01;
                    render.master_gain = (!at_default).then_some(db);
                },
                config_seed: |live, render, _env| {
                    if let Some(db) = render.master_gain {
                        let gain = crate::dsp::db::db_to_linear(db);
                        if gain.is_finite() {
                            live.master_gain = gain.clamp(0.0, crate::live_params::MAX_LINEAR_GAIN);
                        }
                    }
                },
            },
            OptionSpec {
                key: "output_mode",
                kind: OptionKind::Enum(&["speaker", "binaural"]),
                default: OptionDefault::Str("speaker"),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "outputMode.selectTitle",
                help_i18n_key: Some("help.outputMode"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_OUTPUT_MODE),
                set: |live, raw, _env| {
                    let mode = crate::live_params::OutputMode::from_str(raw_str(raw)?)?;
                    live.binaural.output_mode = mode;
                    Some(mode.as_str().to_string())
                },
                get_json: |live| live.binaural.output_mode.as_str().into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).output_mode =
                        Some(live.binaural.output_mode.as_str().to_string());
                },
                config_seed: |live, render, _env| {
                    if let Some(mode) = binaural_cfg(render)
                        .and_then(|b| b.output_mode.as_deref())
                        .and_then(crate::live_params::OutputMode::from_str)
                    {
                        live.binaural.output_mode = mode;
                    }
                },
            },
            OptionSpec {
                key: "binaural_mode",
                kind: OptionKind::Enum(&["direct", "cascaded"]),
                default: OptionDefault::Str("direct"),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.mode",
                help_i18n_key: None,
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_MODE),
                set: |live, raw, _env| {
                    let mode = crate::live_params::BinauralMode::from_str(raw_str(raw)?)?;
                    live.binaural.mode = mode;
                    Some(mode.as_str().to_string())
                },
                get_json: |live| live.binaural.mode.as_str().into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).mode = Some(live.binaural.mode.as_str().to_string());
                },
                config_seed: |live, render, _env| {
                    if let Some(mode) = binaural_cfg(render)
                        .and_then(|b| b.mode.as_deref())
                        .and_then(crate::live_params::BinauralMode::from_str)
                    {
                        live.binaural.mode = mode;
                    }
                },
            },
            OptionSpec {
                key: "hrir_source",
                kind: OptionKind::Str,
                default: OptionDefault::Str("saf"),
                flags: OptionFlags::NONE,
                group: Some(&HRIR_SOURCE),
                i18n_key: "binaural.hrtfSource",
                help_i18n_key: Some("help.binaural.hrtf"),
                legacy_control_addr: LegacyAddr::Exact(osc_contract::CONTROL_BINAURAL_HRIR_SOURCE),
                set: |live, raw, _env| {
                    use crate::binaural::HrirSource;
                    let raw = raw_str(raw)?.trim();
                    if raw.is_empty() {
                        return None;
                    }
                    // A bare `sofa` / `brir` reopens the file last named for it (a
                    // selector, or the config); without one it stays bare, and the
                    // embedded KEMAR set plays while the status says why.
                    let source = match HrirSource::from_str(raw)? {
                        HrirSource::Sofa(p) if p.is_empty() => {
                            HrirSource::Sofa(live.binaural.last_sofa_path.as_str().into())
                        }
                        HrirSource::Brir(p) if p.is_empty() => {
                            HrirSource::Brir(live.binaural.last_brir_path.as_str().into())
                        }
                        other => other,
                    };
                    remember_hrir_file(&mut live.binaural, &source);
                    let canonical = hrir_selector(&source);
                    live.binaural.hrir_source = source;
                    Some(canonical)
                },
                get_json: |live| hrir_selector(&live.binaural.hrir_source).into(),
                // The selector, with the SOFA and BRIR files in their own keys: the
                // file in use, else the one last named, so a save while another
                // source renders keeps the file for the next time it is chosen.
                config_store: |render, live, _env| {
                    use crate::binaural::HrirSource;
                    let (selector, sofa, brir) = match &live.binaural.hrir_source {
                        HrirSource::Sofa(p) if !p.is_empty() => ("sofa".to_string(), Some(p), None),
                        HrirSource::Brir(p) if !p.is_empty() => ("brir".to_string(), None, Some(p)),
                        other => (hrir_selector(other), None, None),
                    };
                    let file = |active: Option<&std::sync::Arc<str>>, last: &str| {
                        active
                            .map(|p| &**p)
                            .or_else(|| (!last.is_empty()).then_some(last))
                            .map(std::path::PathBuf::from)
                    };
                    let bin = binaural_cfg_mut(render);
                    bin.hrir_source = Some(selector);
                    bin.hrtf_sofa_path = file(sofa, &live.binaural.last_sofa_path);
                    bin.brir_sofa_path = file(brir, &live.binaural.last_brir_path);
                },
                // The two file keys are remembered whatever the selector says; a
                // bare "sofa" / "brir" then takes its file from its own key, and
                // falls back to the embedded KEMAR set without one.
                config_seed: |live, render, _env| {
                    use crate::binaural::HrirSource;
                    let Some(bin) = binaural_cfg(render) else {
                        return;
                    };
                    let file = |path: Option<&std::path::PathBuf>| {
                        path.map(|p| p.to_string_lossy().into_owned())
                    };
                    if let Some(path) = file(bin.hrtf_sofa_path.as_ref()) {
                        live.binaural.last_sofa_path = path;
                    }
                    if let Some(path) = file(bin.brir_sofa_path.as_ref()) {
                        live.binaural.last_brir_path = path;
                    }
                    let Some(source) = bin.hrir_source.as_deref().and_then(HrirSource::from_str)
                    else {
                        return;
                    };
                    let source = match source {
                        HrirSource::Sofa(p) if p.is_empty() => file(bin.hrtf_sofa_path.as_ref())
                            .map_or(HrirSource::SafKemar, |p| HrirSource::Sofa(p.into())),
                        HrirSource::Brir(p) if p.is_empty() => file(bin.brir_sofa_path.as_ref())
                            .map_or(HrirSource::SafKemar, |p| HrirSource::Brir(p.into())),
                        other => other,
                    };
                    remember_hrir_file(&mut live.binaural, &source);
                    live.binaural.hrir_source = source;
                },
            },
            OptionSpec {
                key: "brir_head_tracking",
                kind: OptionKind::Enum(&["auto", "on", "off"]),
                default: OptionDefault::Str("auto"),
                flags: OptionFlags::NONE,
                group: Some(&BRIR),
                i18n_key: "binaural.brirHeadTracking",
                help_i18n_key: Some("help.binaural.brirHeadTracking"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_BRIR_HEAD_TRACKING,
                ),
                // `auto` follows whether head tracking is in use (an OSC address
                // with the `osc` source, or a helper source); a bool (or on / off)
                // forces every orientation resident, or only the front one.
                set: |live, raw, _env| {
                    let value = match raw {
                        RawOptionValue::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                            "auto" => None,
                            "on" | "true" | "all" => Some(true),
                            "off" | "false" | "front" => Some(false),
                            _ => return None,
                        },
                        other => Some(raw_bool(other)?),
                    };
                    live.binaural.brir.head_tracking = value;
                    Some(brir_head_tracking_str(value).to_string())
                },
                get_json: |live| brir_head_tracking_str(live.binaural.brir.head_tracking).into(),
                config_store: |render, live, _env| {
                    binaural_cfg_mut(render).brir_head_tracking = live.binaural.brir.head_tracking;
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = binaural_cfg(render).and_then(|b| b.brir_head_tracking) {
                        live.binaural.brir.head_tracking = Some(v);
                    }
                },
            },
            OptionSpec {
                key: "reflections_enabled",
                kind: OptionKind::Bool,
                default: OptionDefault::Bool(false),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.earlyReflections",
                help_i18n_key: Some("help.binaural.earlyReflections"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REFLECTIONS_ENABLED,
                ),
                set: |live, raw, _env| {
                    let enabled = raw_bool(raw)?;
                    live.binaural.reflections.enabled = enabled;
                    Some(bool_canonical(enabled))
                },
                get_json: |live| live.binaural.reflections.enabled.into(),
                config_store: |render, live, _env| {
                    reflections_cfg_mut(render).enabled = Some(live.binaural.reflections.enabled);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reflections_cfg(render).and_then(|r| r.enabled) {
                        live.binaural.reflections.enabled = v;
                    }
                },
            },
            OptionSpec {
                key: "reflections_level",
                kind: UNIT_LEVEL_KIND,
                default: OptionDefault::Float(0.5),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.reflectionLevel",
                help_i18n_key: Some("help.binaural.reflectionLevel"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REFLECTIONS_LEVEL,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, UNIT_LEVEL_KIND, any_value)?;
                    live.binaural.reflections.level = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reflections.level.into(),
                config_store: |render, live, _env| {
                    reflections_cfg_mut(render).level = Some(live.binaural.reflections.level);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reflections_cfg(render).and_then(|r| r.level)
                        && v.is_finite()
                        && true
                    {
                        live.binaural.reflections.level = v.clamp(0.0, 1.0);
                    }
                },
            },
            OptionSpec {
                key: "reflections_wall_cutoff_hz",
                kind: WALL_CUTOFF_KIND,
                default: OptionDefault::Float(6000.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.wallDamping",
                help_i18n_key: Some("help.binaural.wallDamping"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REFLECTIONS_WALL_CUTOFF,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, WALL_CUTOFF_KIND, any_value)?;
                    live.binaural.reflections.wall_cutoff_hz = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reflections.wall_cutoff_hz.into(),
                config_store: |render, live, _env| {
                    reflections_cfg_mut(render).wall_cutoff_hz =
                        Some(live.binaural.reflections.wall_cutoff_hz);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reflections_cfg(render).and_then(|r| r.wall_cutoff_hz)
                        && v.is_finite()
                        && true
                    {
                        live.binaural.reflections.wall_cutoff_hz = v.clamp(
                            crate::binaural::reflections::MIN_WALL_CUTOFF_HZ,
                            crate::binaural::reflections::MAX_WALL_CUTOFF_HZ,
                        );
                    }
                },
            },
            OptionSpec {
                key: "reflections_room_width_m",
                kind: REFLECTION_ROOM_KIND,
                default: OptionDefault::Float(4.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.roomWidth",
                help_i18n_key: Some("help.binaural.room"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_WIDTH,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, REFLECTION_ROOM_KIND, positive)?;
                    live.binaural.reflections.room_size_m[0] = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reflections.room_size_m[0].into(),
                config_store: |render, live, _env| {
                    reflections_cfg_mut(render).room_width_m =
                        Some(live.binaural.reflections.room_size_m[0]);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reflections_cfg(render).and_then(|r| r.room_width_m)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reflections.room_size_m[0] = v.clamp(
                            crate::binaural::reflections::MIN_ROOM_M,
                            crate::binaural::reflections::MAX_ROOM_M,
                        );
                    }
                },
            },
            OptionSpec {
                key: "reflections_room_depth_m",
                kind: REFLECTION_ROOM_KIND,
                default: OptionDefault::Float(5.0),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.roomDepth",
                help_i18n_key: Some("help.binaural.room"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_DEPTH,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, REFLECTION_ROOM_KIND, positive)?;
                    live.binaural.reflections.room_size_m[1] = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reflections.room_size_m[1].into(),
                config_store: |render, live, _env| {
                    reflections_cfg_mut(render).room_depth_m =
                        Some(live.binaural.reflections.room_size_m[1]);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reflections_cfg(render).and_then(|r| r.room_depth_m)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reflections.room_size_m[1] = v.clamp(
                            crate::binaural::reflections::MIN_ROOM_M,
                            crate::binaural::reflections::MAX_ROOM_M,
                        );
                    }
                },
            },
            OptionSpec {
                key: "reflections_room_height_m",
                kind: REFLECTION_ROOM_KIND,
                default: OptionDefault::Float(2.7),
                flags: OptionFlags::NONE,
                group: None,
                i18n_key: "binaural.roomHeight",
                help_i18n_key: Some("help.binaural.room"),
                legacy_control_addr: LegacyAddr::Exact(
                    osc_contract::CONTROL_BINAURAL_REFLECTIONS_ROOM_HEIGHT,
                ),
                set: |live, raw, _env| {
                    let v = raw_float_if(raw, REFLECTION_ROOM_KIND, positive)?;
                    live.binaural.reflections.room_size_m[2] = v;
                    Some(format!("{v}"))
                },
                get_json: |live| live.binaural.reflections.room_size_m[2].into(),
                config_store: |render, live, _env| {
                    reflections_cfg_mut(render).room_height_m =
                        Some(live.binaural.reflections.room_size_m[2]);
                },
                config_seed: |live, render, _env| {
                    if let Some(v) = reflections_cfg(render).and_then(|r| r.room_height_m)
                        && v.is_finite()
                        && v > 0.0
                    {
                        live.binaural.reflections.room_size_m[2] = v.clamp(
                            crate::binaural::reflections::MIN_ROOM_M,
                            crate::binaural::reflections::MAX_ROOM_M,
                        );
                    }
                },
            },
        ];
    }

    fn schema(spec: &OptionSpec) -> serde_json::Value {
        schema_entry(
            spec.key,
            spec.kind,
            spec.default,
            spec.flags,
            spec.group,
            spec.i18n_key,
            spec.help_i18n_key,
        )
    }

    /// What a client may send, refused values included.
    fn raws() -> Vec<RawOptionValue<'static>> {
        let mut raws: Vec<RawOptionValue<'static>> = [
            -1.0,
            0.0,
            0.05,
            0.123_456_789,
            0.25,
            0.5,
            // Within the tolerances around 1: of the smoothing's setter, of the
            // master gain's save, and just past the latter.
            0.999_999_5,
            1.000_5,
            1.002,
            1.0,
            2.5,
            2.0,
            2.000_05,
            8.0,
            20.0,
            150.0,
            180.0,
            360.0,
            8_000.0,
            3e9,
            1e12,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ]
        .into_iter()
        .map(RawOptionValue::Number)
        .collect();
        raws.extend([
            RawOptionValue::Str(" 0.7 "),
            RawOptionValue::Str("12"),
            RawOptionValue::Str("x"),
            RawOptionValue::Str("true"),
            RawOptionValue::Bool(true),
            RawOptionValue::Bool(false),
            RawOptionValue::Null,
            RawOptionValue::Numbers(&[1.0]),
            RawOptionValue::Numbers(&[0.5, 2.5]),
            RawOptionValue::Numbers(&[-1.0, 1e12]),
            RawOptionValue::Numbers(&[f64::NAN, 1.0]),
            RawOptionValue::Numbers(&[0.5, 2.5, 150.0]),
            RawOptionValue::Numbers(&[1e-6, 0.123_456_789, 3e9]),
            RawOptionValue::Numbers(&[1.0, f64::NAN, 1.0]),
            RawOptionValue::Numbers(&[1.0, 2.0, f64::INFINITY]),
            RawOptionValue::Numbers(&[1.0, 2.0, 1.0, 1.0]),
        ]);
        raws.extend(TEXTS.iter().map(|text| RawOptionValue::Str(text)));
        raws
    }

    /// What an enum row may be sent or find in a file: canonical spellings,
    /// aliases, other cases, spaces, and strings no row knows.
    const TEXTS: &[&str] = &[
        "none",
        "linear",
        "Quadratic",
        "inverse-square",
        "inversesquare",
        " linear ",
        "spherical",
        "euclidean",
        "Chebyshev",
        "cube",
        "vbap",
        "BaryCenter",
        "distance",
        " Experimental_Distance ",
        "hybrid",
        "plugin_backend",
        "Plugin_Backend",
        "quat",
        " Rotation_Vector ",
        "ypr",
        "osc",
        "nx",
        " Sony ",
        " /head ",
        "x",
        "Z",
        "y+x",
        "xz",
        "zy",
        "xyz",
        "exact",
        "off",
        "fine",
        " Medium ",
        "coarse",
        "custom",
        " Bridge ",
        "auto",
        "direct",
        "Polar",
        "precomputed_cartesian",
        "speakers",
        " Headphone ",
        "Objects",
        "virtual-speakers",
        "on",
        " All ",
        "front",
        "KEMAR",
        "sofa",
        " sofa:/data/A b.sofa ",
        "sofa:",
        "brir",
        "brir:/data/room.sofa",
        "pinna:rd:120:999",
        "PRTF",
        "",
        "bogus",
    ];

    /// Client values to start from, one at least off each enum row's default.
    const STARTS: &[Option<RawOptionValue<'static>>] = &[
        None,
        Some(RawOptionValue::Number(1.0)),
        Some(RawOptionValue::Number(2.5)),
        Some(RawOptionValue::Str("linear")),
        Some(RawOptionValue::Str("chebyshev")),
        Some(RawOptionValue::Str("z")),
        Some(RawOptionValue::Str("coarse")),
        Some(RawOptionValue::Str("custom")),
        Some(RawOptionValue::Str("realtime")),
        Some(RawOptionValue::Str("experimental_distance")),
        Some(RawOptionValue::Str("spherical")),
        Some(RawOptionValue::Str("euler")),
        Some(RawOptionValue::Str("sony")),
        Some(RawOptionValue::Str("binaural")),
        Some(RawOptionValue::Str("cascaded")),
        Some(RawOptionValue::Str("sofa:/data/a.sofa")),
        Some(RawOptionValue::Str("on")),
        Some(RawOptionValue::Numbers(&[0.5, 3.0])),
    ];

    /// Write `value` into a compared row's saved field as a hand-edited file
    /// would, bypassing every check.
    fn poke(key: &str, render: &mut RenderConfig, value: f64) {
        match key {
            "reverb_enabled" => reverb_cfg_mut(render).enabled = Some(value > 0.0),
            "reverb_level" => reverb_cfg_mut(render).level = Some(value as f32),
            "reverb_rt60_s" => reverb_cfg_mut(render).rt60_s = Some(value as f32),
            "reverb_predelay_ms" => reverb_cfg_mut(render).predelay_ms = Some(value as f32),
            "reverb_size" => reverb_cfg_mut(render).size = Some(value as f32),
            "reverb_rt60_low_ratio" => reverb_cfg_mut(render).rt60_low_ratio = Some(value as f32),
            "reverb_rt60_high_ratio" => reverb_cfg_mut(render).rt60_high_ratio = Some(value as f32),
            "brir_max_length_s" => binaural_cfg_mut(render).brir_max_length_s = Some(value as f32),
            "brir_tail_floor_db" => {
                binaural_cfg_mut(render).brir_tail_floor_db = Some(value as f32)
            }
            "brir_room_level_db" => {
                binaural_cfg_mut(render).brir_room_level_db = Some(value as f32)
            }
            "binaural_unit_scale_m" => binaural_cfg_mut(render).unit_scale_m = Some(value as f32),
            "binaural_head_radius_m" => binaural_cfg_mut(render).head_radius_m = Some(value as f32),
            "binaural_air_absorption" => {
                binaural_cfg_mut(render).air_absorption = Some(value > 0.0)
            }
            "binaural_diffuse_field_eq" => {
                binaural_cfg_mut(render).diffuse_field_eq = Some(value > 0.0)
            }
            "binaural_sphere_coordinates" => {
                binaural_cfg_mut(render).sphere_coordinates = Some(value > 0.0)
            }
            // A room saved in ratios: every axis the same value. The rear
            // and lower alone, over the default length.
            "room_ratio" => render.room_ratio = Some(format!("{value},{value},{value}")),
            "room_ratio_rear" => render.room_ratio_rear = Some(value as f32),
            "room_ratio_lower" => render.room_ratio_lower = Some(value as f32),
            "room_ratio_center_blend" => render.room_ratio_center_blend = Some(value as f32),
            "head_tracking_smoothing" => {
                head_tracking_cfg_mut(render).smoothing = Some(value as f32)
            }
            "head_tracking_sony_port" => {
                head_tracking_cfg_mut(render).sony_port = Some(value as i64)
            }
            "head_tracking_invert" => head_tracking_cfg_mut(render).invert = Some(value > 0.0),
            "evaluation_object_size_intervals" => {
                render.evaluation_object_size_intervals = Some(value as usize)
            }
            "distance_diffuse" => render.distance_diffuse = Some(value > 0.0),
            "distance_diffuse_threshold" => render.distance_diffuse_threshold = Some(value as f32),
            "distance_diffuse_curve" => render.distance_diffuse_curve = Some(value as f32),
            "evaluation_cartesian_x_size" => {
                render.evaluation_cartesian_x_size = Some(value as usize)
            }
            "evaluation_cartesian_y_size" => {
                render.evaluation_cartesian_y_size = Some(value as usize)
            }
            "evaluation_cartesian_z_size" => {
                render.evaluation_cartesian_z_size = Some(value as usize)
            }
            "evaluation_cartesian_z_neg_size" => {
                render.evaluation_cartesian_z_neg_size = Some(value as usize)
            }
            "vbap_azimuth_resolution" => render.vbap_azimuth_resolution = Some(value as i32),
            "vbap_elevation_resolution" => render.vbap_elevation_resolution = Some(value as i32),
            "vbap_distance_res" => render.vbap_distance_res = Some(value as i32),
            "vbap_distance_max" => render.vbap_distance_max = Some(value as f32),
            "render_evaluation_position_interpolation" => {
                render.render_evaluation_position_interpolation = Some(value > 0.0)
            }
            "vbap_allow_negative_z" => render.vbap_allow_negative_z = Some(value > 0.0),
            "hybrid_curve_smoothing" => render.hybrid_curve_smoothing = Some(value as f32),
            // The other ear in range, so that each is seen on its own.
            "binaural_ear_gains" => binaural_cfg_mut(render).ear_gains = Some([value as f32, 0.75]),
            "master_gain" => render.master_gain = Some(value as f32),
            "brir_head_tracking" => binaural_cfg_mut(render).brir_head_tracking = Some(value > 0.0),
            "reflections_enabled" => reflections_cfg_mut(render).enabled = Some(value > 0.0),
            "reflections_level" => reflections_cfg_mut(render).level = Some(value as f32),
            "reflections_wall_cutoff_hz" => {
                reflections_cfg_mut(render).wall_cutoff_hz = Some(value as f32)
            }
            "reflections_room_width_m" => {
                reflections_cfg_mut(render).room_width_m = Some(value as f32)
            }
            "reflections_room_depth_m" => {
                reflections_cfg_mut(render).room_depth_m = Some(value as f32)
            }
            "reflections_room_height_m" => {
                reflections_cfg_mut(render).room_height_m = Some(value as f32)
            }
            other => panic!("no poke for `{other}`"),
        }
    }

    /// As [`poke`], a string into an enum row's saved field; `false` for a row
    /// that is not one.
    fn poke_text(key: &str, render: &mut RenderConfig, text: &str) -> bool {
        let field = match key {
            "vbap_distance_model" => &mut render.vbap_distance_model,
            "distance_model_metric" => &mut render.distance_model_metric,
            "distance_diffuse_metric" => &mut render.distance_diffuse_metric,
            "distance_diffuse_mirror_axes" => &mut render.distance_diffuse_mirror_axes,
            "hrir_update_lattice" => &mut binaural_cfg_mut(render).hrir_update_lattice,
            "evaluation_grid" => &mut render.evaluation_grid,
            "render_evaluation_mode" => &mut render.render_evaluation_mode,
            "render_backend" => &mut render.render_backend,
            "hybrid_external_backend" => &mut render.hybrid_external_backend,
            "hybrid_internal_backend" => &mut render.hybrid_internal_backend,
            "hybrid_metric" => &mut render.hybrid_metric,
            "head_tracking_osc_address" => &mut head_tracking_cfg_mut(render).osc_address,
            "head_tracking_format" => &mut head_tracking_cfg_mut(render).format,
            "head_tracking_source" => &mut head_tracking_cfg_mut(render).source,
            "output_mode" => &mut binaural_cfg_mut(render).output_mode,
            "binaural_mode" => &mut binaural_cfg_mut(render).mode,
            "hrir_source" => &mut binaural_cfg_mut(render).hrir_source,
            _ => return false,
        };
        *field = Some(text.to_owned());
        true
    }

    /// A saved value of a compared row.
    #[derive(Debug, Clone, Copy)]
    enum Saved {
        Absent,
        Number(f64),
        Text(&'static str),
    }

    const SAVED: [f64; 13] = [
        -1.0,
        0.0,
        0.05,
        0.5,
        1.0,
        2.5,
        20.0,
        150.0,
        8_000.0,
        1e12,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];

    /// A config holding the sections a save may write into, filled by the
    /// hand-written rows from a live state of their own.
    fn populated() -> RenderConfig {
        let mut live = LiveParams::default();
        let env = OptionEnv::detached();
        for spec in replaced::ROWS {
            let default = (spec.get_json)(&LiveParams::default());
            for start in STARTS.iter().flatten() {
                let mut started = live.clone();
                (spec.set)(&mut started, start, &env);
                if (spec.get_json)(&started) != default {
                    live = started;
                }
            }
            // An enum row is off its default, so that a save writes it. (A
            // number may be bounded onto its default.)
            if poke_text(spec.key, &mut RenderConfig::default(), "") {
                assert_ne!(
                    (spec.get_json)(&live),
                    (spec.get_json)(&LiveParams::default()),
                    "{}: no start is off its default",
                    spec.key
                );
            }
        }
        let mut render = RenderConfig::default();
        for spec in replaced::ROWS {
            (spec.config_store)(&mut render, &live, &env);
        }
        render
    }

    /// The folded groups, as runs of [`replaced::ROWS`]: the registry row
    /// before each, its length, and the row after it (none is `""`), as they
    /// were.
    const GROUPS: &[(&str, usize, &str)] = &[
        ("reflections_room_height_m", 7, "head_tracking_smoothing"),
        ("brir_head_tracking", 8, "reflections_enabled"),
        ("hrir_update_lattice", 4, "vbap_distance_model"),
        ("room_ratio_center_blend", 7, "evaluation_grid"),
        ("binaural_lfe_gain_db", 1, "room_ratio"),
        ("distance_diffuse_mirror_axes", 8, "vbap_azimuth_resolution"),
        ("vbap_allow_negative_z", 5, "render_backend"),
        ("render_evaluation_position_interpolation", 5, "output_mode"),
        ("reverb_rt60_high_ratio", 6, "binaural_ear_gains"),
        ("head_tracking_sony_port", 2, ""),
        ("hybrid_metric", 4, "brir_max_length_s"),
        ("binaural_sphere_coordinates", 6, "reverb_enabled"),
    ];

    /// The folded rows: each behaves as the row it replaced, and the
    /// registry lists each group where it was, in its order (the schema's).
    #[test]
    fn a_folded_row_behaves_as_the_row_it_replaced() {
        let keys = |rows: &[OptionSpec]| rows.iter().map(|spec| spec.key).collect::<Vec<_>>();
        assert_eq!(keys(nested::ROWS), keys(replaced::ROWS));
        for (generated, hand) in nested::ROWS.iter().zip(replaced::ROWS) {
            assert_behaves_as(generated, hand, &OptionEnv::detached());
        }
        let mut rows = replaced::ROWS;
        for &(before, len, after) in GROUPS {
            let (group, rest) = rows.split_at(len);
            rows = rest;
            let first = LIVE_OPTIONS
                .iter()
                .position(|spec| spec.key == group[0].key)
                .expect("listed");
            assert_eq!(keys(&LIVE_OPTIONS[first..first + len]), keys(group));
            assert_eq!(LIVE_OPTIONS[first - 1].key, before);
            let next = LIVE_OPTIONS.get(first + len);
            assert_eq!(next.map_or("", |spec| spec.key), after);
        }
        assert!(rows.is_empty(), "a folded row in no group");
    }

    /// Rows whose live field is zero, or empty, until a renderer's live
    /// params are seeded.
    const SET_BY_THE_BUILD: &[&str] = &[
        "distance_diffuse_threshold",
        "distance_diffuse_curve",
        "render_evaluation_position_interpolation",
        "render_backend",
        "master_gain",
    ];

    /// Rows an empty section seeds too: the polar grid, laid out as the build
    /// lays its defaults out.
    const ALWAYS_SEEDED: &[&str] = &[
        "vbap_azimuth_resolution",
        "vbap_elevation_resolution",
        "vbap_distance_res",
        "vbap_distance_max",
    ];

    /// Apply a `get_json`-shaped value through the option's setter.
    fn set_from_json(
        spec: &OptionSpec,
        live: &mut LiveParams,
        value: &serde_json::Value,
        env: &OptionEnv,
    ) -> Option<String> {
        with_raw_of(value, |raw| (spec.set)(live, raw, env))
    }

    /// Seed a replaced row as it was seeded: it took some values as written
    /// and left them to a guard behind every row, which put them through the
    /// setter, and what the setter refused back to the value held before.
    fn seed_replaced(
        hand: &OptionSpec,
        live: &mut LiveParams,
        render: &RenderConfig,
        env: &OptionEnv,
    ) {
        let before = (hand.get_json)(live);
        (hand.config_seed)(live, render, env);
        let seeded = (hand.get_json)(live);
        if !hand.kind.admits(&seeded) && set_from_json(hand, live, &seeded, env).is_none() {
            set_from_json(hand, live, &before, env).expect("a sound value before");
        }
        let value = (hand.get_json)(live);
        assert!(hand.kind.admits(&value), "{} ends at {value}", hand.key);
    }

    /// Bring an option left blank within its kind, as
    /// a running renderer holds it.
    fn settle(spec: &OptionSpec, live: &mut LiveParams, env: &OptionEnv) {
        if spec.kind.admits(&(spec.get_json)(live)) {
            return;
        }
        let value = match spec.default {
            OptionDefault::Build => serde_json::json!(7),
            default => default.to_json(),
        };
        set_from_json(spec, live, &value, env).expect("accepted");
        let value = (spec.get_json)(live);
        assert!(spec.kind.admits(&value), "{} settled at {value}", spec.key);
    }

    /// `generated` behaves as `hand` on every layer.
    fn assert_behaves_as(generated: &OptionSpec, hand: &OptionSpec, env: &OptionEnv) {
        let populated = populated();
        {
            let key = generated.key;
            assert_eq!(key, hand.key);
            // Published alike.
            assert_eq!(schema(generated), schema(hand), "{key}: schema");
            assert_eq!(
                format!("{:?}", generated.legacy_control_addr),
                format!("{:?}", hand.legacy_control_addr),
                "{key}: alias"
            );
            // Its default is the structure's, or for the room, which
            // `LiveParams` only holds once seeded, the room an empty section
            // resolves to. Seeding an empty section changes no other row.
            let mut unconfigured = LiveParams::default();
            (hand.config_seed)(&mut unconfigured, &RenderConfig::default(), env);
            if generated.group.is_none_or(|group| group.key != ROOM.key)
                && !ALWAYS_SEEDED.contains(&key)
            {
                assert_eq!(
                    (generated.get_json)(&unconfigured),
                    (generated.get_json)(&LiveParams::default()),
                    "{key}: an empty section seeds nothing"
                );
            }
            // Blank in `LiveParams` until a renderer is built: a
            // reset (the setter given the default) must land on the default.
            if SET_BY_THE_BUILD.contains(&key) {
                let default = generated.default.to_json();
                set_from_json(generated, &mut unconfigured, &default, env).expect("accepted");
            }
            // A row with no fixed default publishes none (compared above).
            if generated.default != OptionDefault::Build {
                assert_eq!(
                    generated.default.to_json(),
                    (generated.get_json)(&unconfigured),
                    "{key}: default"
                );
            }
            for raw in raws() {
                // A client write, from the default and from another value.
                for start in STARTS {
                    let mut by_generated = LiveParams::default();
                    let mut by_hand = LiveParams::default();
                    if let Some(start) = start {
                        (hand.set)(&mut by_generated, start, env);
                        (hand.set)(&mut by_hand, start, env);
                    }
                    let echoed = (generated.set)(&mut by_generated, &raw, env);
                    assert_eq!(
                        echoed,
                        (hand.set)(&mut by_hand, &raw, env),
                        "{key}: set {raw:?}"
                    );
                    let read = (generated.get_json)(&by_generated);
                    assert_eq!(read, (hand.get_json)(&by_hand), "{key}: get after {raw:?}");
                    assert_eq!(read, (hand.get_json)(&by_generated), "{key}: get");
                    // Saved alike, into an empty config and a populated one.
                    for base in [RenderConfig::default(), populated.clone()] {
                        let mut saved_generated = base.clone();
                        let mut saved_hand = base;
                        (generated.config_store)(&mut saved_generated, &by_generated, env);
                        (hand.config_store)(&mut saved_hand, &by_hand, env);
                        assert_eq!(
                            format!("{saved_generated:?}"),
                            format!("{saved_hand:?}"),
                            "{key}: store after {raw:?}"
                        );
                    }
                }
            }
            // Seeded alike from what a file may hold, onto the default and
            // onto another value; nothing saved keeps the live value.
            let is_text = poke_text(key, &mut RenderConfig::default(), "");
            let values: Vec<Saved> = if is_text {
                TEXTS.iter().map(|text| Saved::Text(text)).collect()
            } else {
                SAVED.iter().map(|value| Saved::Number(*value)).collect()
            };
            for value in values.into_iter().chain([Saved::Absent]) {
                let mut render = populated.clone();
                match value {
                    Saved::Number(value) => poke(key, &mut render, value),
                    Saved::Text(text) => assert!(poke_text(key, &mut render, text)),
                    Saved::Absent => render = RenderConfig::default(),
                }
                for start in STARTS {
                    let mut by_generated = LiveParams::default();
                    let mut by_hand = LiveParams::default();
                    if let Some(start) = start {
                        (hand.set)(&mut by_generated, start, env);
                        (hand.set)(&mut by_hand, start, env);
                    }
                    // From a sound value, as every seed starts, the row
                    // alone ends where the replaced one and its guard did.
                    settle(hand, &mut by_generated, env);
                    settle(hand, &mut by_hand, env);
                    (generated.config_seed)(&mut by_generated, &render, env);
                    seed_replaced(hand, &mut by_hand, &render, env);
                    let (seeded, expected) = (
                        (generated.get_json)(&by_generated),
                        (hand.get_json)(&by_hand),
                    );
                    assert_eq!(seeded, expected, "{key}: seed {value:?}");
                }
            }
        }
    }

    /// What a hand-edited file may hold for a number: past either end of every
    /// kind, past an `i32` and an `i64`, no number.
    const HOSTILE: [f64; 15] = [
        -1e30,
        -1.0,
        0.0,
        0.05,
        1.0,
        33.0,
        150.0,
        8_000.0,
        3e9,
        1e12,
        1e19,
        1e30,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];

    /// A section whose option `key` holds `value`: a nested row's field poked,
    /// a flat row's read from YAML. `None` when the file itself is refused (a
    /// negative count).
    fn hostile_section(key: &str, value: f64) -> Option<RenderConfig> {
        let mut render = RenderConfig::default();
        if nested::ROWS.iter().any(|spec| spec.key == key) {
            poke(key, &mut render, value);
            return Some(render);
        }
        let value = if value.is_nan() {
            ".nan".to_owned()
        } else if value.is_infinite() {
            format!("{}.inf", if value < 0.0 { "-" } else { "" })
        } else if value.abs() < 2e19 {
            value.to_string()
        } else {
            // Past every integer the reader knows: a float, or refused.
            format!("{value:e}")
        };
        render = serde_yaml_ng::from_str(&format!("{key}: {value}")).ok()?;
        assert!(render.extra.is_empty(), "{key} is no key of the section");
        Some(render)
    }

    /// Live states as a renderer holds them, every option within its kind:
    /// following a bridge not known yet, one that hints a grid past any
    /// table, and forcing the grid.
    fn sound_lives(env: &OptionEnv) -> Vec<LiveParams> {
        let mut live = LiveParams::default();
        reset_live_to_defaults(&mut live, env);
        for spec in LIVE_OPTIONS {
            settle(spec, &mut live, env);
        }
        let mut hinted = live.clone();
        let cells = usize::MAX;
        hinted.evaluation.bridge_hint = Some(EvaluationGrid {
            mode: LiveEvaluationMode::PrecomputedCartesian,
            cartesian: crate::live_params::CartesianEvaluationParams {
                x_size: cells,
                y_size: cells,
                z_size: cells,
                z_neg_size: cells,
            },
            allow_negative_z: true,
        });
        let mut forced = live.clone();
        forced.evaluation.source = EvaluationGridSource::Custom;
        let lives = vec![live, hinted, forced];
        for live in &lives {
            for spec in LIVE_OPTIONS {
                let value = (spec.get_json)(live);
                assert!(spec.kind.admits(&value), "{} starts at {value}", spec.key);
            }
        }
        lives
    }

    /// Every numeric row brings what a file holds within its kind, with
    /// nothing behind it to check: whatever it reads, and wherever it starts
    /// from, the live value stays one the option accepts, and is noted once at
    /// most.
    #[test]
    fn every_numeric_row_bounds_its_own_seed() {
        let env = OptionEnv::detached();
        let lives = sound_lives(&env);
        let mut violations = Vec::new();
        for spec in LIVE_OPTIONS {
            if !matches!(
                spec.kind,
                OptionKind::Float { .. } | OptionKind::FloatArray { .. } | OptionKind::Int { .. }
            ) {
                continue;
            }
            let mut seeded = 0;
            for value in HOSTILE {
                let Some(stated) = hostile_section(spec.key, value) else {
                    continue;
                };
                seeded += 1;
                for source in [None, Some("bridge"), Some("custom")] {
                    let mut render = stated.clone();
                    render.evaluation_grid = source.map(str::to_owned);
                    for start in &lives {
                        let mut live = start.clone();
                        let notes = SeedNotes::default();
                        (spec.config_seed)(&mut live, &render, &env.noting(&notes));
                        let notes = notes.take();
                        assert!(notes.len() <= 1, "{}: {value}: {notes:?}", spec.key);
                        let read = (spec.get_json)(&live);
                        if !spec.kind.admits(&read) {
                            violations.push(format!("{}: {value} left {read}", spec.key));
                        }
                    }
                }
            }
            // The six counts an unsigned 32-bit field can hold, at least.
            assert!(seeded >= 6, "{}: only {seeded} sections", spec.key);
        }
        violations.dedup();
        assert!(violations.is_empty(), "{}", violations.join("\n"));
    }

    /// The same for a text a file may hold, in every row that is not a number.
    #[test]
    fn every_text_row_keeps_to_what_its_option_accepts() {
        let env = OptionEnv::detached();
        let lives = sound_lives(&env);
        let mut rows = 0;
        for spec in LIVE_OPTIONS {
            let numeric = matches!(
                spec.kind,
                OptionKind::Float { .. } | OptionKind::FloatArray { .. } | OptionKind::Int { .. }
            );
            if numeric || spec.kind == OptionKind::Bool {
                continue;
            }
            // Its own spellings too: no list above has them all.
            let own: &[&str] = match spec.kind {
                OptionKind::Enum(allowed) => allowed,
                _ => &[],
            };
            let mut seeded = 0;
            for text in TEXTS.iter().chain(&["", "\u{0}", "nan"]).chain(own) {
                let mut render = RenderConfig::default();
                if !poke_text(spec.key, &mut render, text) {
                    // A flat row reads its own key.
                    let yaml = format!("{}: {text:?}", spec.key);
                    let Ok(read) = serde_yaml_ng::from_str(&yaml) else {
                        continue;
                    };
                    render = read;
                    if !render.extra.is_empty() {
                        // Saved elsewhere, as a boolean (the BRIR's tracking),
                        // or a value the file's reader kept as unknown.
                        continue;
                    }
                }
                seeded += 1;
                for start in &lives {
                    let mut live = start.clone();
                    (spec.config_seed)(&mut live, &render, &env);
                    let read = (spec.get_json)(&live);
                    assert!(
                        spec.kind.admits(&read),
                        "{}: {text:?} left {read}",
                        spec.key
                    );
                }
            }
            assert!(
                seeded > 0 || spec.key == "brir_head_tracking",
                "{}: nothing seeded",
                spec.key
            );
            rows += usize::from(seeded > 0);
        }
        assert!(rows > 20, "only {rows} rows seeded");
    }

    /// The options a reset leaves alone hold what the bridge hinted, whatever
    /// that is, when a profile switch seeds them: each is within its kind
    /// after its seed, its key in the file or not.
    #[test]
    fn a_seed_bounds_the_grid_a_bridge_left_in_the_live_state() {
        let env = OptionEnv::detached();
        let mut seeded = 0;
        for cells in [0, usize::MAX] {
            let hint = EvaluationGrid {
                mode: LiveEvaluationMode::PrecomputedCartesian,
                cartesian: crate::live_params::CartesianEvaluationParams {
                    x_size: cells,
                    y_size: cells,
                    z_size: cells,
                    z_neg_size: cells,
                },
                allow_negative_z: true,
            };
            for source in [None, Some("bridge"), Some("custom")] {
                let mut live = LiveParams::default();
                live.evaluation.bridge_hint = Some(hint);
                hint.apply(&mut live);
                reset_live_to_defaults(&mut live, &env);
                assert_eq!(live.evaluation.cartesian.x_size, cells, "left alone");
                let render = RenderConfig {
                    evaluation_grid: source.map(str::to_owned),
                    ..RenderConfig::default()
                };
                seed_live_from_config(&mut live, &render, &env);
                for spec in LIVE_OPTIONS {
                    let read = (spec.get_json)(&live);
                    seeded += 1;
                    assert!(
                        spec.kind.admits(&read),
                        "{}: {cells} cells, {source:?} left {read}",
                        spec.key
                    );
                }
            }
        }
        assert_eq!(seeded, 6 * LIVE_OPTIONS.len());
    }

    /// The same for a room given in metres, which the room rows read when no
    /// ratio key is there.
    #[test]
    fn the_room_rows_bound_a_room_in_metres() {
        let env = OptionEnv::detached();
        let metres: [fn(&mut RenderConfig) -> &mut Option<f32>; 5] = [
            |render| &mut render.room_width_m,
            |render| &mut render.room_front_m,
            |render| &mut render.room_height_m,
            |render| &mut render.room_rear_m,
            |render| &mut render.room_lower_m,
        ];
        let mut seeded = 0;
        for value in HOSTILE {
            // One measure hostile, then all of them.
            for hostile in 0..=metres.len() {
                let mut render = RenderConfig::default();
                for (index, field) in metres.iter().enumerate() {
                    let whole = hostile == metres.len();
                    *field(&mut render) = Some(if whole || index == hostile {
                        value as f32
                    } else {
                        4.0
                    });
                }
                for spec in LIVE_OPTIONS {
                    if spec.group.is_none_or(|group| group.key != ROOM.key) {
                        continue;
                    }
                    for mut live in sound_lives(&env) {
                        (spec.config_seed)(&mut live, &render, &env);
                        seeded += 1;
                        let read = (spec.get_json)(&live);
                        assert!(
                            spec.kind.admits(&read),
                            "{}: measure {hostile} at {value} left {read}",
                            spec.key
                        );
                    }
                }
            }
        }
        // Four rows, from three live states.
        assert_eq!(seeded, HOSTILE.len() * (metres.len() + 1) * 4 * 3);
    }

    /// Where a value out of its kind ends: a number at the bound it is past,
    /// no number nowhere (the live value stays), but for the polar grid's
    /// range, whose layout reads it as the least. An infinity is a number past
    /// the bound for most flat rows and the hybrid smoothing, and none for
    /// the others.
    #[test]
    fn a_hostile_value_ends_where_its_row_says() {
        let env = OptionEnv::detached();
        let seeded = |key: &str, value: f64| {
            let mut live = sound_lives(&env).remove(0);
            let spec = crate::options::find(key).expect("a row");
            // Off its default and off its bounds, so that "kept" shows.
            let start = RawOptionValue::Number(if key == "auto_gain_ceiling_db" {
                -3.0
            } else {
                0.7
            });
            (spec.set)(&mut live, &start, &env).expect("accepted");
            let kept = (spec.get_json)(&live);
            let render = hostile_section(key, value).expect("a section");
            (spec.config_seed)(&mut live, &render, &env);
            let read = (spec.get_json)(&live);
            (read != kept).then(|| read.as_f64().expect("a number") as f32)
        };
        for (key, least, greatest) in [
            ("crossover_fir_transition_ratio", 0.05, 2.0),
            ("dialogue_gain_db", -12.0, 12.0),
            ("binaural_lfe_gain_db", -20.0, 15.0),
            ("hybrid_curve_smoothing", 0.0, 1.0),
        ] {
            assert_eq!(seeded(key, f64::NAN), None, "{key}");
            assert_eq!(seeded(key, 1e30), Some(greatest), "{key}");
            assert_eq!(seeded(key, f64::INFINITY), Some(greatest), "{key}");
            assert_eq!(seeded(key, f64::NEG_INFINITY), Some(least), "{key}");
        }
        for (key, greatest) in [
            ("auto_gain_ceiling_db", 0.0),
            ("drc_weight", 1.0),
            ("distance_diffuse_threshold", 100.0),
            ("distance_diffuse_curve", 100.0),
            ("brir_max_length_s", 10.0),
            ("binaural_unit_scale_m", 100.0),
            ("vbap_distance_max", 1000.0),
        ] {
            let no_number = (key == "vbap_distance_max").then_some(0.01);
            assert_eq!(seeded(key, f64::NAN), no_number, "{key}");
            assert_eq!(seeded(key, f64::INFINITY), None, "{key}");
            assert_eq!(seeded(key, 1e30), Some(greatest), "{key}");
        }
        // A count from 2^63 up once wrapped to the least.
        for value in [33.0, 9_223_372_036_854_775_808.0, 1e19] {
            if value > usize::MAX as f64 {
                // The file is refused where a `usize` cannot hold it.
                continue;
            }
            assert_eq!(seeded("sample_ramp_stride", value), Some(32.0), "{value}");
        }
    }

    /// Each row that brings a saved value within its kind notes it, once, as
    /// the file has it.
    #[test]
    fn a_row_that_bounds_a_saved_value_notes_it() {
        let env = OptionEnv::detached();
        for (key, value) in [
            ("crossover_fir_transition_ratio", f64::NAN),
            ("drc_weight", f64::NAN),
            ("dialogue_gain_db", f64::NAN),
            ("binaural_lfe_gain_db", f64::NAN),
            ("hybrid_curve_smoothing", f64::NAN),
            ("auto_gain_ceiling_db", 3.0),
            ("distance_diffuse_threshold", 1e12),
            ("distance_diffuse_curve", 1e12),
            ("brir_max_length_s", 150.0),
            ("binaural_unit_scale_m", 150.0),
            ("evaluation_object_size_intervals", 3e9),
            ("evaluation_cartesian_x_size", 3e9),
            ("evaluation_cartesian_y_size", 3e9),
            ("evaluation_cartesian_z_size", 3e9),
            ("evaluation_cartesian_z_neg_size", 3e9),
            ("vbap_distance_max", 1e12),
            ("sample_ramp_stride", 150.0),
        ] {
            let spec = crate::options::find(key).expect("a row");
            let mut live = sound_lives(&env).remove(0);
            let render = hostile_section(key, value).expect("a section");
            let notes = SeedNotes::default();
            (spec.config_seed)(&mut live, &render, &env.noting(&notes));
            let saved = match spec.kind {
                OptionKind::Int { .. } => value.to_string(),
                _ => (value as f32).to_string(),
            };
            assert_eq!(notes.take(), [(key, saved)]);
        }
    }

    /// A file a save wrote is read back without a word, at the defaults and
    /// with every numeric option at either end of its kind.
    #[test]
    fn a_saved_config_is_seeded_without_a_note() {
        let env = OptionEnv::detached();
        let mut stored = 0;
        for end in [None, Some(false), Some(true)] {
            for start in sound_lives(&env) {
                if start.evaluation.bridge_hint.is_some() {
                    // Its hint is past any table: not one a save follows.
                    continue;
                }
                let mut live = start.clone();
                for spec in LIVE_OPTIONS {
                    let Some(greatest) = end else { continue };
                    let pick = |min: f64, max: f64| if greatest { max } else { min };
                    let bound = match spec.kind {
                        OptionKind::Float { min, max, .. } => pick(min.into(), max.into()),
                        OptionKind::Int { min, max } => pick(min as f64, max as f64),
                        _ => continue,
                    };
                    (spec.set)(&mut live, &RawOptionValue::Number(bound), &env).expect("accepted");
                    stored += 1;
                }
                let mut render = RenderConfig::default();
                for spec in LIVE_OPTIONS {
                    (spec.config_store)(&mut render, &live, &env);
                }
                // Through the file.
                let yaml = serde_yaml_ng::to_string(&render).expect("yaml");
                let render: RenderConfig = serde_yaml_ng::from_str(&yaml).expect("read back");
                let mut reloaded = start;
                let notes = SeedNotes::default();
                for spec in LIVE_OPTIONS {
                    (spec.config_seed)(&mut reloaded, &render, &env.noting(&notes));
                }
                assert_eq!(notes.take(), [], "greatest: {end:?}");
            }
        }
        assert!(stored > 100, "{stored}");
    }

    /// The backend rows take any registered backend, not the built-in ones
    /// alone: compared again where a plugin has registered one.
    #[test]
    fn a_folded_backend_row_behaves_as_the_row_it_replaced_with_a_plugin_backend() {
        use crate::backend_registry::{BackendBuildCtx, BackendBuildPlan, BackendFactory};
        use crate::spatial_renderer::SpatialRenderer;
        use crate::speaker_layout::SpeakerLayout;

        struct Plugin;
        impl crate::plugin::PluginFactory for Plugin {
            fn id(&self) -> &'static str {
                "plugin_backend"
            }
        }
        impl BackendFactory for Plugin {
            fn build_plan(&self, _ctx: &BackendBuildCtx<'_>) -> Option<BackendBuildPlan> {
                None
            }
        }

        let layout = SpeakerLayout::preset("5.1").expect("preset");
        let control = SpatialRenderer::new(crate::test_support::spec(layout))
            .expect("renderer")
            .renderer_control();
        control.register_backend(Box::new(Plugin));
        let env = OptionEnv::of(&control);
        for key in [
            "render_backend",
            "hybrid_external_backend",
            "hybrid_internal_backend",
        ] {
            let row = |rows: &'static [OptionSpec]| {
                rows.iter().find(|spec| spec.key == key).expect("a row")
            };
            let mut live = LiveParams::default();
            let plugin = RawOptionValue::Str("plugin_backend");
            let echoed = (row(nested::ROWS).set)(&mut live, &plugin, &env);
            assert_eq!(echoed.as_deref(), Some("plugin_backend"), "{key}");
            assert_behaves_as(row(nested::ROWS), row(replaced::ROWS), &env);
        }
    }

    /// The ear gains are written and seeded next to the ears' mutes, which
    /// they leave alone.
    #[test]
    fn the_ear_gains_leave_the_mutes_alone() {
        let env = OptionEnv::detached();
        let row = &nested::binaural_ear_gains;
        let mut live = LiveParams::default();
        live.binaural.ears[1].muted = true;
        let ears = |live: &LiveParams| live.binaural.ears.map(|ear| (ear.gain, ear.muted));
        (row.set)(&mut live, &RawOptionValue::Numbers(&[0.5, 2.0]), &env).expect("accepted");
        assert_eq!(ears(&live), [(0.5, false), (2.0, true)]);
        let mut render = RenderConfig::default();
        // One out of range keeps its ear's gain; the other is taken.
        binaural_cfg_mut(&mut render).ear_gains = Some([4.5, 3.0]);
        (row.config_seed)(&mut live, &render, &env);
        assert_eq!(ears(&live), [(0.5, false), (3.0, true)]);
    }

    /// The tracker source reads and writes more than its own value: a source
    /// this build does not know is kept in the file until one is chosen. In each
    /// of these states the folded row sets, saves and seeds as the row it
    /// replaced, the mark of the kept source included.
    #[test]
    fn the_folded_tracker_source_keeps_an_unknown_one_as_the_row_it_replaced() {
        let env = OptionEnv::detached();
        let row = |rows: &'static [OptionSpec]| {
            let key = "head_tracking_source";
            rows.iter().find(|spec| spec.key == key).expect("a row")
        };
        let (generated, hand) = (row(nested::ROWS), row(replaced::ROWS));
        let state = |live: &LiveParams| {
            let tracking = &live.binaural.tracking;
            (tracking.source, tracking.unknown_source_kept)
        };
        let mut configs = vec![RenderConfig::default()];
        for saved in [None, Some("osc"), Some(" NX "), Some("sony"), Some("newer")] {
            let mut render = RenderConfig::default();
            head_tracking_cfg_mut(&mut render).source = saved.map(str::to_owned);
            configs.push(render);
        }
        for source in ["osc", "nx", "sony"] {
            for kept in [false, true] {
                let mut live = LiveParams::default();
                live.binaural.tracking.source = HeadTrackingSource::parse(source).expect("known");
                live.binaural.tracking.unknown_source_kept = kept;
                for raw in raws() {
                    let (mut by_generated, mut by_hand) = (live.clone(), live.clone());
                    assert_eq!(
                        (generated.set)(&mut by_generated, &raw, &env),
                        (hand.set)(&mut by_hand, &raw, &env),
                        "set {raw:?}"
                    );
                    assert_eq!(state(&by_generated), state(&by_hand), "set {raw:?}");
                }
                for render in &configs {
                    let (mut by_generated, mut by_hand) = (render.clone(), render.clone());
                    (generated.config_store)(&mut by_generated, &live, &env);
                    (hand.config_store)(&mut by_hand, &live, &env);
                    assert_eq!(format!("{by_generated:?}"), format!("{by_hand:?}"));
                    let (mut by_generated, mut by_hand) = (live.clone(), live.clone());
                    (generated.config_seed)(&mut by_generated, render, &env);
                    (hand.config_seed)(&mut by_hand, render, &env);
                    assert_eq!(state(&by_generated), state(&by_hand), "seed");
                }
            }
        }
        // In words: kept through a save, until the default itself is chosen.
        let mut render = configs.pop().expect("the unknown one");
        let saved =
            |render: &RenderConfig| head_tracking_cfg(render).and_then(|h| h.source.clone());
        let mut live = LiveParams::default();
        (generated.config_seed)(&mut live, &render, &env);
        (generated.config_store)(&mut render, &live, &env);
        assert_eq!(saved(&render).as_deref(), Some("newer"));
        (generated.set)(&mut live, &RawOptionValue::Str("osc"), &env).expect("accepted");
        (generated.config_store)(&mut render, &live, &env);
        assert_eq!(saved(&render), None);
    }

    /// The HRIR source reads and writes more than its own value: the SOFA and
    /// the BRIR file last named, which its published value does not show. In
    /// each of these states the folded row sets, saves and seeds as the row it
    /// replaced.
    #[test]
    fn the_folded_hrir_source_keeps_its_files_as_the_row_it_replaced() {
        let env = OptionEnv::detached();
        let row = |rows: &'static [OptionSpec]| {
            let key = "hrir_source";
            rows.iter().find(|spec| spec.key == key).expect("a row")
        };
        let (generated, hand) = (row(nested::ROWS), row(replaced::ROWS));
        let state = |live: &LiveParams| {
            let bin = &live.binaural;
            (
                bin.hrir_source.clone(),
                bin.last_sofa_path.clone(),
                bin.last_brir_path.clone(),
            )
        };
        let files = [None, Some("/data/kept.sofa")];
        let mut configs = vec![RenderConfig::default()];
        for saved in TEXTS.iter().map(|text| Some(*text)).chain([None]) {
            for sofa in files {
                for brir in files {
                    let mut render = RenderConfig::default();
                    let bin = binaural_cfg_mut(&mut render);
                    bin.hrir_source = saved.map(str::to_owned);
                    bin.hrtf_sofa_path = sofa.map(Into::into);
                    bin.brir_sofa_path = brir.map(Into::into);
                    configs.push(render);
                }
            }
        }
        for source in [
            "saf",
            "sofa",
            "sofa:/a",
            "brir",
            "brir:/b",
            "pinna:rd:120:50",
        ] {
            for sofa in ["", "/last.sofa"] {
                for brir in ["", "/last_brir.sofa"] {
                    let mut live = LiveParams::default();
                    live.binaural.hrir_source = HrirSource::from_str(source).expect("known");
                    live.binaural.last_sofa_path = sofa.to_owned();
                    live.binaural.last_brir_path = brir.to_owned();
                    for raw in raws() {
                        let (mut by_generated, mut by_hand) = (live.clone(), live.clone());
                        assert_eq!(
                            (generated.set)(&mut by_generated, &raw, &env),
                            (hand.set)(&mut by_hand, &raw, &env),
                            "set {raw:?}"
                        );
                        assert_eq!(state(&by_generated), state(&by_hand), "set {raw:?}");
                    }
                    for render in &configs {
                        let (mut by_generated, mut by_hand) = (render.clone(), render.clone());
                        (generated.config_store)(&mut by_generated, &live, &env);
                        (hand.config_store)(&mut by_hand, &live, &env);
                        assert_eq!(format!("{by_generated:?}"), format!("{by_hand:?}"));
                        let (mut by_generated, mut by_hand) = (live.clone(), live.clone());
                        (generated.config_seed)(&mut by_generated, render, &env);
                        (hand.config_seed)(&mut by_hand, render, &env);
                        assert_eq!(state(&by_generated), state(&by_hand), "seed");
                    }
                }
            }
        }
        // In words: a file named once is reopened by the bare selector, and
        // saved in its own key while another source renders.
        let mut live = LiveParams::default();
        for text in ["sofa:/a.sofa", "saf"] {
            (generated.set)(&mut live, &RawOptionValue::Str(text), &env).expect("accepted");
        }
        let mut render = RenderConfig::default();
        (generated.config_store)(&mut render, &live, &env);
        let saved = binaural_cfg(&render).expect("a section");
        assert_eq!(saved.hrir_source.as_deref(), Some("saf"));
        assert_eq!(
            saved.hrtf_sofa_path.as_deref(),
            Some(std::path::Path::new("/a.sofa"))
        );
        let mut live = LiveParams::default();
        (generated.config_seed)(&mut live, &render, &env);
        let echoed = (generated.set)(&mut live, &RawOptionValue::Str("sofa"), &env);
        assert_eq!(echoed.as_deref(), Some("sofa:/a.sofa"));
    }

    /// Each dimension of the listening room is an element of one array, which
    /// a row writes and seeds without touching the other two.
    #[test]
    fn a_listening_room_dimension_leaves_the_others_alone() {
        let env = OptionEnv::detached();
        let rows = [
            nested::reflections_room_width_m,
            nested::reflections_room_depth_m,
            nested::reflections_room_height_m,
        ];
        for (axis, row) in rows.iter().enumerate() {
            let mut expected = LiveParams::default().binaural.reflections.room_size_m;
            expected[axis] = 7.5;
            let mut live = LiveParams::default();
            (row.set)(&mut live, &RawOptionValue::Number(7.5), &env).expect("accepted");
            assert_eq!(
                live.binaural.reflections.room_size_m, expected,
                "{}",
                row.key
            );
            let mut render = RenderConfig::default();
            (row.config_store)(&mut render, &live, &env);
            let mut live = LiveParams::default();
            (row.config_seed)(&mut live, &render, &env);
            assert_eq!(
                live.binaural.reflections.room_size_m, expected,
                "{}",
                row.key
            );
        }
    }

    /// An empty OSC address is no address at all, whether a client sends it or
    /// the file holds it: the published value does not tell the two apart.
    #[test]
    fn an_empty_tracking_address_is_none() {
        let env = OptionEnv::detached();
        let row = &nested::head_tracking_osc_address;
        let mut live = LiveParams::default();
        let sent = RawOptionValue::Str(" /head ");
        (row.set)(&mut live, &sent, &env).expect("accepted");
        assert_eq!(live.binaural.tracking.address.as_deref(), Some("/head"));
        (row.set)(&mut live, &RawOptionValue::Str("  "), &env).expect("accepted");
        assert_eq!(live.binaural.tracking.address, None);
        (row.set)(&mut live, &sent, &env).expect("accepted");
        let mut render = RenderConfig::default();
        head_tracking_cfg_mut(&mut render).osc_address = Some(String::new());
        (row.config_seed)(&mut live, &render, &env);
        assert_eq!(live.binaural.tracking.address, None);
    }

    const GRID_KEYS: &[&str] = &[
        "evaluation_grid",
        "render_evaluation_mode",
        "evaluation_object_size_intervals",
        "evaluation_cartesian_x_size",
        "evaluation_cartesian_y_size",
        "evaluation_cartesian_z_size",
        "evaluation_cartesian_z_neg_size",
        "vbap_allow_negative_z",
    ];

    /// The grid rows depend on more than their own value: on where the grid
    /// comes from, on the bridge's hint, on whether the renderer settled its
    /// grid and on the table installed. In each of these states a folded row
    /// sets, saves and seeds the whole evaluation layer as the row it replaced.
    #[test]
    fn a_folded_grid_row_behaves_as_the_row_it_replaced_in_every_grid_state() {
        use crate::live_params::CartesianEvaluationParams;
        use crate::spatial_renderer::SpatialRenderer;
        use crate::speaker_layout::SpeakerLayout;

        let control = || {
            let layout = SpeakerLayout::preset("5.1").expect("preset");
            SpatialRenderer::new(crate::test_support::spec(layout))
                .expect("renderer")
                .renderer_control()
        };
        let settled = control();
        let unsettled = control();
        unsettled.keep_grid_as_loaded();
        let envs = [
            OptionEnv::detached(),
            OptionEnv::of(&settled),
            OptionEnv::of(&unsettled),
        ];
        assert_eq!(envs.map(|env| env.grid_settled()), [true, true, false]);
        assert!(envs[1].installed_grid().is_some());

        let hint = EvaluationGrid {
            mode: LiveEvaluationMode::PrecomputedPolar,
            cartesian: CartesianEvaluationParams {
                x_size: 11,
                y_size: 12,
                z_size: 13,
                z_neg_size: 14,
            },
            allow_negative_z: true,
        };
        let mut lives = Vec::new();
        for source in [EvaluationGridSource::Bridge, EvaluationGridSource::Custom] {
            for bridge_hint in [None, Some(hint)] {
                for mode in [
                    LiveEvaluationMode::Auto,
                    LiveEvaluationMode::Realtime,
                    LiveEvaluationMode::PrecomputedCartesian,
                ] {
                    // A size of zero is what the floors are for.
                    for cells in [0, 7] {
                        let mut live = LiveParams::default();
                        live.evaluation.source = source;
                        live.evaluation.bridge_hint = bridge_hint;
                        live.evaluation.mode = mode;
                        live.evaluation.object_size_intervals = cells;
                        live.evaluation.cartesian = CartesianEvaluationParams {
                            x_size: cells,
                            y_size: cells * 2,
                            z_size: cells * 3,
                            z_neg_size: cells * 4,
                        };
                        live.evaluation.allow_negative_z = cells == 0;
                        lives.push(live);
                    }
                }
            }
        }

        // What a file may say of the grid: one key alone, or every key.
        let mut renders = vec![RenderConfig::default()];
        let saved = |render: &mut RenderConfig, key: &str, number: f64, text: &str| {
            if !poke_text(key, render, text) {
                poke(key, render, number);
            }
        };
        for (number, source, mode) in [
            (0.0, "bridge", "auto"),
            (5.0, "custom", "realtime"),
            (1e12, "custom", "polar"),
            (3.0, "custom", "auto"),
            (4.0, "custom", "bogus"),
            (6.0, "bogus", "cartesian"),
        ] {
            let mut whole = RenderConfig::default();
            for key in GRID_KEYS {
                let text = if *key == "evaluation_grid" {
                    source
                } else {
                    mode
                };
                let mut alone = RenderConfig::default();
                saved(&mut alone, key, number, text);
                saved(&mut whole, key, number, text);
                // Under a source that is stated, too.
                let mut sourced = alone.clone();
                sourced.evaluation_grid = Some(source.to_owned());
                renders.extend([alone, sourced]);
            }
            renders.push(whole);
        }

        // Every value of the layer the rows may touch.
        let state = |live: &LiveParams| {
            let e = &live.evaluation;
            (
                (e.source, e.mode, e.cartesian),
                (e.allow_negative_z, e.object_size_intervals, e.bridge_hint),
            )
        };
        let row = |rows: &'static [OptionSpec], key: &str| {
            rows.iter().find(|spec| spec.key == key).expect("a row")
        };
        for key in GRID_KEYS {
            let generated = row(nested::ROWS, key);
            let hand = row(replaced::ROWS, key);
            for env in &envs {
                for live in &lives {
                    for raw in raws() {
                        let (mut by_generated, mut by_hand) = (live.clone(), live.clone());
                        assert_eq!(
                            (generated.set)(&mut by_generated, &raw, env),
                            (hand.set)(&mut by_hand, &raw, env),
                            "{key}: set {raw:?}"
                        );
                        assert_eq!(state(&by_generated), state(&by_hand), "{key}: {raw:?}");
                    }
                    for render in &renders {
                        let (mut by_generated, mut by_hand) = (render.clone(), render.clone());
                        (generated.config_store)(&mut by_generated, live, env);
                        (hand.config_store)(&mut by_hand, live, env);
                        assert_eq!(
                            format!("{by_generated:?}"),
                            format!("{by_hand:?}"),
                            "{key}: store"
                        );
                        // The row alone, against the replaced one and the
                        // guard it relied on (as above).
                        let mut start = live.clone();
                        settle(hand, &mut start, env);
                        let (mut by_generated, mut by_hand) = (start.clone(), start);
                        (generated.config_seed)(&mut by_generated, render, env);
                        seed_replaced(hand, &mut by_hand, render, env);
                        assert_eq!(state(&by_generated), state(&by_hand), "{key}: seed");
                    }
                }
            }
        }
    }

    /// The polar grid a config lays out, in numbers: the defaults over the
    /// elevations rendered, and counts brought onto whole degree steps.
    #[test]
    fn the_polar_grid_is_seeded_as_the_build_lays_it_out() {
        let env = OptionEnv::detached();
        let seeded = |render: &RenderConfig, negative_z: bool| {
            let mut live = LiveParams::default();
            live.evaluation.allow_negative_z = negative_z;
            for key in ALWAYS_SEEDED {
                let row = nested::ROWS.iter().find(|spec| spec.key == *key);
                (row.expect("a row").config_seed)(&mut live, render, &env);
            }
            let polar = live.evaluation.polar;
            (
                (polar.azimuth_values, polar.elevation_values),
                (polar.distance_res, polar.distance_max),
            )
        };
        let absent = RenderConfig::default();
        assert_eq!(seeded(&absent, true), ((360, 180), (8, 2.0)));
        assert_eq!(seeded(&absent, false), ((360, 90), (8, 2.0)));
        let saved = RenderConfig {
            vbap_azimuth_resolution: Some(100),
            vbap_elevation_resolution: Some(45),
            vbap_distance_res: Some(5),
            vbap_distance_max: Some(3.0),
            ..Default::default()
        };
        assert_eq!(seeded(&saved, true), ((90, 45), (5, 3.0)));
        assert_eq!(seeded(&saved, false), ((90, 45), (5, 3.0)));
    }

    /// A row of floats (`[f32; N]`) on the layers the room's joint rows do
    /// not use: rounded when saved, at its default within 1e-4 on every axis,
    /// bounded when seeded, and not seeded when an axis is no number.
    #[test]
    fn a_float_array_value_saves_bounds_and_seeds_each_axis() {
        let kind = OptionKind::FloatArray {
            len: 3,
            min: 0.5,
            max: 10.0,
            step: 0.1,
        };
        let value = [1.234_567_9_f32, 2.0, 3.0];
        assert_eq!(value.stored(), [1.234_568, 2.0, 3.0]);
        assert!([1.000_05_f32, 2.0, 3.0].is_default([1.0, 2.0, 3.0]));
        assert!(![1.0_f32, 2.0, 3.001].is_default([1.0, 2.0, 3.0]));
        assert_eq!([0.1_f32, 5.0, 20.0].bounded(kind), [0.5, 5.0, 10.0]);
        let any = |_: f32| true;
        assert_eq!(
            [0.1_f32, 5.0, 20.0].seeded(kind, any),
            Some([0.5, 5.0, 10.0])
        );
        assert_eq!([1.0_f32, f32::NAN, 1.0].seeded(kind, any), None);
        assert_eq!([1.0_f32, f32::NAN, 1.0].clamped(kind), None);
        assert_eq!(
            [0.1_f32, 5.0, f32::INFINITY].clamped(kind),
            Some([0.5, 5.0, 10.0])
        );
        assert_eq!([1.0_f32, 1.0, f32::INFINITY].seeded(kind, any), None);
        assert_eq!(value.canonical(), "1.2345679,2,3");
        assert_eq!(
            value.to_json(),
            serde_json::json!([1.2345679_f32, 2.0, 3.0])
        );
    }

    /// Every value an enum row publishes is applied, echoed and read back in
    /// that same spelling. (The rows replaced spell through the same types,
    /// so the comparison above cannot see a spelling change.)
    #[test]
    fn a_published_enum_value_is_its_own_canonical_spelling() {
        let env = OptionEnv::detached();
        for spec in nested::ROWS {
            let OptionKind::Enum(values) = spec.kind else {
                continue;
            };
            for value in values {
                let mut live = LiveParams::default();
                let echoed = (spec.set)(&mut live, &RawOptionValue::Str(value), &env);
                assert_eq!(echoed.as_deref(), Some(*value), "{}", spec.key);
                assert_eq!((spec.get_json)(&live), serde_json::json!(value));
            }
        }
    }

    /// An unrounded row keeps every digit in the file, and is absent within
    /// 1e-4 of its default.
    #[test]
    fn an_unrounded_nested_row_is_saved_as_it_is() {
        let env = OptionEnv::detached();
        let row = &nested::distance_diffuse_curve;
        let mut live = LiveParams::default();
        let mut render = RenderConfig::default();
        for (value, saved) in [
            (0.123_456_79_f32, Some(0.123_456_79_f32)),
            (1.000_05, None),
            (1.000_2, Some(1.000_2)),
        ] {
            live.distance_diffuse_curve = value;
            (row.config_store)(&mut render, &live, &env);
            assert_eq!(render.distance_diffuse_curve, saved, "{value}");
        }
    }

    #[test]
    fn a_sparse_nested_row_is_absent_at_its_default_and_creates_no_section() {
        let env = OptionEnv::detached();
        let row = &sparse::nested::reverb_size;
        let mut live = LiveParams::default();
        // At the default: nothing written, no section created.
        let mut render = RenderConfig::default();
        (row.config_store)(&mut render, &live, &env);
        assert!(binaural_cfg(&render).is_none());
        // Off the default: written rounded, the section created.
        assert!((row.set)(&mut live, &RawOptionValue::Number(1.234_567_89), &env).is_some());
        (row.config_store)(&mut render, &live, &env);
        assert_eq!(reverb_cfg(&render).and_then(|r| r.size), Some(1.234_568));
        // Back at the default: the field cleared, the section kept.
        (row.set)(&mut live, &RawOptionValue::Number(1.0), &env);
        (row.config_store)(&mut render, &live, &env);
        let section = reverb_cfg(&render).expect("kept");
        assert_eq!(section.size, None);
        // Seeded through its predicate: a refused value keeps the live one.
        let mut seeded = LiveParams::default();
        reverb_cfg_mut(&mut render).size = Some(-1.0);
        (row.config_seed)(&mut seeded, &render, &env);
        assert_eq!(
            (row.get_json)(&seeded),
            (row.get_json)(&LiveParams::default())
        );
        reverb_cfg_mut(&mut render).size = Some(1.5);
        (row.config_seed)(&mut seeded, &render, &env);
        assert_eq!((row.get_json)(&seeded), serde_json::json!(1.5_f32));
    }
}
