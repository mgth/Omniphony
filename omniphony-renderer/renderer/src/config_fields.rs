//! Single source of truth for `RenderConfig` option fields.
//!
//! Historically each option's default lived in 3–4 places (clap
//! `default_value_t`, the FFI `from_render_config` `unwrap_or(..)`, and the
//! "skip if == default" thresholds in *both* config writers), which drift
//! independently. Each option declared here owns its default exactly once and
//! exposes a symmetric `get` / `store` pair so every read and write site goes
//! through the same logic:
//!
//! - [`DEFAULT`](self) — the canonical default value, referenced by clap and
//!   by the FFI reader instead of a hard-coded literal.
//! - `get(&RenderConfig) -> Option<T>` — typed read.
//! - `store(&mut RenderConfig, T)` — writes `Some(v)` only when `v` differs
//!   from the default, `None` otherwise. Both the CLI (`effective_to_config`)
//!   and the live (`save_live_config`) writers call this, so their skip-if-
//!   default behaviour can no longer diverge.
//!
//! The descriptor centralises only the *config* side (key + default + get/
//! store). Extracting the value from the runtime source (`RenderArgs` for the
//! CLI, `LiveParams` for the live path) stays a one-liner at the call site,
//! because those types live in other crates.

use crate::config::RenderConfig;

/// Declare a config option as a `{ DEFAULT, get, store }` descriptor module.
///
/// `eq` is the equality used by `store` to decide whether a value equals the
/// default; pass `i32::eq` / `bool::eq` for exact types or a tolerance closure
/// (e.g. `|a: &f32, b: &f32| (a - b).abs() < 1e-4`) for floats so the existing
/// writer thresholds are reproduced exactly.
macro_rules! render_field {
    (
        $(#[$meta:meta])*
        $vis:vis $name:ident : $ty:ty = $default:expr,
        field = $field:ident,
        eq = $eq:expr
    ) => {
        $(#[$meta])*
        $vis mod $name {
            use super::RenderConfig;

            /// Canonical default — the single copy of this field's default.
            pub const DEFAULT: $ty = $default;

            /// Read the configured value, if present.
            pub fn get(cfg: &RenderConfig) -> Option<$ty> {
                cfg.$field.clone()
            }

            /// Store `value`, writing `Some` only when it differs from
            /// [`DEFAULT`] (skip-if-default), `None` otherwise.
            pub fn store(cfg: &mut RenderConfig, value: $ty) {
                let eq: fn(&$ty, &$ty) -> bool = $eq;
                cfg.$field = if eq(&value, &DEFAULT) {
                    None
                } else {
                    Some(value)
                };
            }
        }
    };
}

/// Declare a `String`-typed config option. Same `{ DEFAULT, get, store }`
/// shape as [`render_field!`], but `DEFAULT` is a `&'static str` (String is
/// not const-constructible) and `store` accepts any `AsRef<str>` so call sites
/// can pass a `&str` or an owned `String`.
macro_rules! render_field_str {
    (
        $(#[$meta:meta])*
        $vis:vis $name:ident = $default:expr,
        field = $field:ident
    ) => {
        $(#[$meta])*
        $vis mod $name {
            use super::RenderConfig;

            /// Canonical default — the single copy of this field's default.
            pub const DEFAULT: &str = $default;

            /// Read the configured value, if present.
            pub fn get(cfg: &RenderConfig) -> Option<String> {
                cfg.$field.clone()
            }

            /// Store `value`, writing `Some` only when it differs from
            /// [`DEFAULT`] (skip-if-default), `None` otherwise.
            pub fn store(cfg: &mut RenderConfig, value: impl AsRef<str>) {
                let value = value.as_ref();
                cfg.$field = if value == DEFAULT {
                    None
                } else {
                    Some(value.to_string())
                };
            }
        }
    };
}

render_field! {
    /// Number of distance cells across the polar VBAP precompute table
    /// (`render.vbap_distance_res`). Pilot field for the descriptor scheme.
    pub vbap_distance_res: i32 = 8,
    field = vbap_distance_res,
    eq = i32::eq
}

render_field! {
    /// Polar VBAP azimuth cell count across [-180°, +180°]
    /// (`render.vbap_azimuth_resolution`).
    pub vbap_azimuth_resolution: i32 = 360,
    field = vbap_azimuth_resolution,
    eq = i32::eq
}

render_field! {
    /// Polar VBAP elevation cell count (`render.vbap_elevation_resolution`).
    pub vbap_elevation_resolution: i32 = 180,
    field = vbap_elevation_resolution,
    eq = i32::eq
}

render_field! {
    /// Maximum distance covered by the polar VBAP table
    /// (`render.vbap_distance_max`). Float field: the live writer used a 1e-4
    /// tolerance and the CLI writer `f32::EPSILON`; unified here on 1e-4 (the
    /// more robust threshold — only sub-1e-4 float noise is now treated as the
    /// default on the CLI side).
    pub vbap_distance_max: f32 = 2.0,
    field = vbap_distance_max,
    eq = |a: &f32, b: &f32| (a - b).abs() < 1e-4
}

render_field! {
    /// Minimum VBAP spread floor for point sources (`render.vbap_spread_min`).
    pub vbap_spread_min: f32 = 0.0,
    field = vbap_spread_min,
    eq = |a: &f32, b: &f32| *a == *b
}

render_field! {
    /// Maximum VBAP spread cap for fully-diffuse objects
    /// (`render.vbap_spread_max`).
    pub vbap_spread_max: f32 = 1.0,
    field = vbap_spread_max,
    eq = |a: &f32, b: &f32| *a == *b
}

render_field! {
    /// Interpolate between neighbouring VBAP table cells on lookup
    /// (`render.render_evaluation_position_interpolation`). Default is *on*
    /// (true), so only an explicit `false` is persisted. This also fixes a CLI
    /// writer asymmetry where disabling interpolation was previously dropped
    /// (it wrote `Some(true)` / `None`, never `Some(false)`).
    pub render_evaluation_position_interpolation: bool = true,
    field = render_evaluation_position_interpolation,
    eq = bool::eq
}

// ── Lot 2: distance / spread ──

render_field! {
    /// Distance at which distance-based spread reaches 0.0
    /// (`render.spread_distance_range`). The CLI writer used exact `!= 1.0`,
    /// the live writer a 1e-4 tolerance; unified on 1e-4.
    pub spread_distance_range: f32 = 1.0,
    field = spread_distance_range,
    eq = |a: &f32, b: &f32| (a - b).abs() < 1e-4
}

render_field! {
    /// Curve exponent for distance-based spread (`render.spread_distance_curve`).
    pub spread_distance_curve: f32 = 1.0,
    field = spread_distance_curve,
    eq = |a: &f32, b: &f32| (a - b).abs() < 1e-4
}

render_field! {
    /// Enable distance-based antipodal diffuse blending (`render.distance_diffuse`).
    pub distance_diffuse: bool = false,
    field = distance_diffuse,
    eq = bool::eq
}

render_field! {
    /// ADM distance at which the distance-diffuse blend reaches 100% direct
    /// (`render.distance_diffuse_threshold`).
    pub distance_diffuse_threshold: f32 = 1.0,
    field = distance_diffuse_threshold,
    eq = |a: &f32, b: &f32| (a - b).abs() < 1e-4
}

render_field! {
    /// Curve exponent for the distance-diffuse blend weight
    /// (`render.distance_diffuse_curve`).
    pub distance_diffuse_curve: f32 = 1.0,
    field = distance_diffuse_curve,
    eq = |a: &f32, b: &f32| (a - b).abs() < 1e-4
}

render_field_str! {
    /// Distance attenuation model id (`render.vbap_distance_model`), e.g.
    /// "none", "linear", "quadratic", "inverse-square".
    pub vbap_distance_model = "none",
    field = vbap_distance_model
}

// ── Lot 3: gain / loudness ──

render_field! {
    /// Master output gain in dB (`render.master_gain`). The CLI writer used
    /// exact `!= 0.0`, the live writer a 0.01 dB tolerance (it derives dB from
    /// the linear live gain); unified on 0.01 dB (sub-0.01 dB is inaudible).
    pub master_gain: f32 = 0.0,
    field = master_gain,
    eq = |a: &f32, b: &f32| (a - b).abs() <= 0.01
}

// ── Lot 4: OSC ──

render_field! {
    /// Pre-enable OSC audio-level metering for the configured default target
    /// (`render.osc_metering`). Consumed by the CLI at startup
    /// (`OscSender::set_default_metering`); the live path does not persist it
    /// (Studio toggles metering per-client at runtime).
    pub osc_metering: bool = false,
    field = osc_metering,
    eq = bool::eq
}

render_field! {
    /// Enable OSC metadata output (`render.osc`).
    pub osc: bool = false,
    field = osc,
    eq = bool::eq
}

/// Store whether OSC is on, so that it reads back the same. Off is
/// normally left out (the default), but a config with a
/// `remote_control_port` and no `osc` key starts the control server (the
/// documented one-key setup): there an off is written out, explicit.
///
/// An off the file already said explicitly is kept, whatever the
/// environment of this save: the same file read later under
/// `OMNIPHONY_OSC_PORT` (a workflow launcher) would otherwise open the
/// unauthenticated control port the user turned off.
pub fn store_osc_enabled(cfg: &mut RenderConfig, enabled: bool) {
    let explicit_off = cfg.osc == Some(false);
    osc::store(cfg, enabled);
    // So does `OMNIPHONY_OSC_PORT` in the environment the config is read
    // in: an off saved without the key would come back on.
    if !enabled
        && (explicit_off
            || cfg.remote_control_port.is_some()
            || crate::runtime_env::osc_port().is_some())
    {
        cfg.osc = Some(false);
    }
}

render_field_str! {
    /// OSC target host (`render.osc_host`).
    pub osc_host = "127.0.0.1",
    field = osc_host
}

render_field_str! {
    /// Address the OSC control port listens on (`render.osc_bind`). Loopback
    /// by default: the control port can load native libraries and write
    /// files, so only a client on this machine reaches it unless the user
    /// opens it to the network with `0.0.0.0` (a remote Studio, head tracking
    /// from a phone). A remote client never gets the controls that touch
    /// files or the process, whatever this says.
    pub osc_bind = "127.0.0.1",
    field = osc_bind
}

render_field! {
    /// OSC target port (`render.osc_port`).
    pub osc_port: u16 = 9000,
    field = osc_port,
    eq = u16::eq
}

render_field! {
    /// Port of the authenticated control listener for clients on other
    /// machines (`render.remote_control_port`, `docs/remote-control.md`):
    /// TLS, paired clients only. 0, the default, is no listener. A startup
    /// setting, read from the config file and never written by a control.
    pub remote_control_port: u16 = 0,
    field = remote_control_port,
    eq = u16::eq
}

render_field_str! {
    /// Address the authenticated control listener binds
    /// (`render.remote_control_bind`): every interface by default, since it
    /// is for other machines and gives nothing before authentication.
    pub remote_control_bind = "0.0.0.0",
    field = remote_control_bind
}

render_field! {
    /// OSC registration listener port (`render.osc_rx_port`).
    pub osc_rx_port: u16 = 9000,
    field = osc_rx_port,
    eq = u16::eq
}

// ── Lot 5a: remaining simple scalar bools/floats ──

render_field! {
    /// Enable VBAP spatial rendering (`render.enable_vbap`).
    pub enable_vbap: bool = false,
    field = enable_vbap,
    eq = bool::eq
}

render_field! {
    /// Deprecated fixed VBAP spread coefficient (`render.vbap_spread`).
    pub vbap_spread: f32 = 0.0,
    field = vbap_spread,
    eq = |a: &f32, b: &f32| *a == *b
}

render_field! {
    /// Continuous mode: keep waiting for new data at stream end
    /// (`render.continuous`).
    pub continuous: bool = false,
    field = continuous,
    eq = bool::eq
}

render_field! {
    /// Bed conformance for spatial content (`render.bed_conform`).
    pub bed_conform: bool = false,
    field = bed_conform,
    eq = bool::eq
}

render_field! {
    /// Derive spread from object distance (`render.spread_from_distance`).
    pub spread_from_distance: bool = false,
    field = spread_from_distance,
    eq = bool::eq
}

// ── Lot 5c: special-cased options (custom descriptors) ──

/// Presentation / substream selector (`render.presentation`). Special-cased:
/// the CLI works in strings ("best" or a number) while the config stores a
/// `u8` (with "best" → absent). Not expressible via the generic macros.
pub mod presentation {
    use super::RenderConfig;

    /// Canonical default — the single copy of this field's default.
    pub const DEFAULT: &str = "best";

    /// Read the configured substream number, if present.
    pub fn get(cfg: &RenderConfig) -> Option<u8> {
        cfg.presentation
    }

    /// Store the CLI string form: `DEFAULT` ("best") or an unparseable value
    /// clears to `None`; a numeric string is stored as the `u8` substream.
    pub fn store(cfg: &mut RenderConfig, value: &str) {
        cfg.presentation = if value == DEFAULT {
            None
        } else {
            value.parse::<u8>().ok()
        };
    }
}

/// HRIR update lattice (`render.binaural.hrir_update_lattice`). Bespoke: it
/// lives in the nested `binaural` section rather than among the `render.*`
/// scalars the generic macros cover, next to the other binaural settings.
pub mod hrir_update_lattice {
    use super::RenderConfig;
    use crate::live_params::HrirUpdateLattice;

    /// Canonical default — the single copy of this field's default.
    pub const DEFAULT: HrirUpdateLattice = HrirUpdateLattice::Exact;

    pub fn get(cfg: &RenderConfig) -> Option<HrirUpdateLattice> {
        cfg.binaural
            .as_ref()?
            .hrir_update_lattice
            .as_deref()
            .and_then(HrirUpdateLattice::from_str)
    }

    /// Skip-if-default: the key stays out of the file at `exact`.
    pub fn store(cfg: &mut RenderConfig, value: HrirUpdateLattice) {
        let stored = (value != DEFAULT).then(|| value.as_str().to_string());
        if stored.is_none() && cfg.binaural.is_none() {
            return; // don't materialise the section just to omit a key
        }
        cfg.binaural
            .get_or_insert_with(Default::default)
            .hrir_update_lattice = stored;
    }
}

/// Room proportions (`render.room_*`). Bespoke: the file stores metres
/// (`room_width_m` … `room_lower_m`, with width as the reference and the
/// layout radius as the scale) while the renderer works in ratios, and the
/// legacy ratio keys (`room_ratio` as a `"w,l,h"` string, `room_ratio_rear`,
/// `room_ratio_lower`) are still read. `room_ratio_center_blend` is stored as
/// is.
///
/// `Room::resolve` is the one reading of a render section into ratios: the
/// renderer construction, the live seed and the profile switch all go through
/// it, so they cannot disagree on a default (rear falls back to the length,
/// lower and the centre blend to one half).
pub mod room {
    use super::RenderConfig;

    /// `width,length,height` when the config sets no room.
    pub const DEFAULT_RATIO: &str = "1.0,2.0,1.0";
    /// Lower extent when the config sets none.
    pub const DEFAULT_LOWER: f32 = 0.5;
    /// Front/rear depth-scale blend at the listener when the config sets none.
    pub const DEFAULT_CENTER_BLEND: f32 = 0.5;
    /// Floor of every room ratio as read from a config.
    pub const MIN_RATIO: f32 = omniphony_geometry::f32::MIN_ROOM_RATIO;
    /// Ceiling of every room ratio, as read from a config and as the room
    /// options take it: far above any real room, so a typo cannot blow the
    /// scene up, and a ratio times the room scale is always a finite length.
    pub const MAX_RATIO: f32 = 100.0;

    /// A room as the renderer consumes it.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Room {
        /// `[width, length (front), height]`.
        pub ratio: [f32; 3],
        pub rear: f32,
        pub lower: f32,
        pub center_blend: f32,
    }

    /// Read a room from its ratio representation: a `"w,l,h"` string and the
    /// optional rear / lower / centre-blend values. An absent rear follows the
    /// length. Every ratio is bounded to [`MIN_RATIO`, `MAX_RATIO`]; a rear or
    /// lower or centre blend that is no number (infinite, not a number) reads
    /// as absent. `Err`
    /// names the malformed part of the string, an infinite part included.
    pub fn parse(
        ratio: &str,
        rear: Option<f32>,
        lower: Option<f32>,
        center_blend: Option<f32>,
    ) -> Result<Room, String> {
        let parts: Vec<&str> = ratio.split(',').collect();
        if parts.len() != 3 {
            return Err(format!(
                "Invalid room-ratio format '{ratio}'. Expected 'width,length,height' (e.g., '1.0,2.0,0.5')"
            ));
        }
        let axis = |index: usize, name: &str| {
            parts[index]
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(MIN_RATIO, MAX_RATIO))
                .ok_or_else(|| format!("Invalid room-ratio {name}: '{}'", parts[index]))
        };
        let ratio = [axis(0, "width")?, axis(1, "length")?, axis(2, "height")?];
        let bounded = |value: Option<f32>, default: f32| {
            value
                .filter(|value| value.is_finite())
                .unwrap_or(default)
                .clamp(MIN_RATIO, MAX_RATIO)
        };
        Ok(Room {
            ratio,
            rear: bounded(rear, ratio[1]),
            lower: bounded(lower, DEFAULT_LOWER),
            center_blend: center_blend
                .filter(|value| value.is_finite())
                .unwrap_or(DEFAULT_CENTER_BLEND)
                .clamp(0.0, 1.0),
        })
    }

    /// The room a render section describes. `Config::load` derives the ratio
    /// keys from the metres, and a host's explicit ratio overrides land on
    /// those keys, so they win; the metres are read directly only for a
    /// section that never went through a load (a save being read back in
    /// memory).
    pub fn resolve(cfg: &RenderConfig) -> Result<Room, String> {
        if cfg.room_ratio.is_none()
            && let Some(derived) = cfg.room_ratios_from_meters()
        {
            return parse(
                &derived.ratio,
                Some(derived.rear),
                Some(derived.lower),
                cfg.room_ratio_center_blend,
            );
        }
        parse(
            cfg.room_ratio.as_deref().unwrap_or(DEFAULT_RATIO),
            cfg.room_ratio_rear,
            cfg.room_ratio_lower,
            cfg.room_ratio_center_blend,
        )
    }

    /// The room scale the room is written against: the radius of the
    /// layout stored in the same section (stored before the room, see
    /// `runtime_control::persist`), else the scale the section stores, 1
    /// without either, within the bounds a room scale reads back in
    /// (`RenderConfig::room_scale`).
    fn radius(cfg: &RenderConfig) -> f32 {
        cfg.current_layout
            .as_ref()
            .map(|layout| layout.radius_m)
            .filter(|radius| !radius.is_nan())
            .or_else(|| cfg.room_scale())
            .unwrap_or(1.0)
            .clamp(
                crate::config::MIN_ROOM_SCALE_M,
                crate::config::MAX_ROOM_SCALE_M,
            )
    }

    /// `ratio` at `scale` metres per ratio unit, rounded to the micrometre
    /// in double precision. A ratio within [`MAX_RATIO`] at a room scale
    /// within its bounds is a finite length; the `--save-config` writer
    /// and the live one both go through here.
    pub fn metres(ratio: f32, scale: f32) -> f32 {
        ((f64::from(ratio) * f64::from(scale) * 1e6).round() / 1e6) as f32
    }

    #[inline]
    fn round6(v: f32) -> f32 {
        (v * 1_000_000.0).round() / 1_000_000.0
    }

    /// Store the room a live state holds (`[width, length, height]`, rear,
    /// lower), whole, once: `room_ratio`'s row writes it, and the rear and
    /// lower rows write nothing of their own (a second write would be made
    /// against the scale the first one stored).
    ///
    /// In metres when the room reads back as it is: width is the reference
    /// and the room scale is width/2, so metres = ratio × the layout radius
    /// (× 2 for the width), the ratio keys and `room_scale_m` are dropped, and
    /// `Config::load` re-derives the ratios. That load re-bases a room on its
    /// width: the scale becomes the width ratio times the radius and every
    /// other ratio is divided by the width ratio. When the scale or one of
    /// those ratios would leave the bounds it is read within (a room 0.5 wide
    /// and 60 long, re-based to 120, say), the room is stored as it is
    /// instead: its ratio keys next to `room_scale_m` at the layout radius,
    /// and no metres. Metres are rounded to the micrometre ([`metres`]), so
    /// a room a few centimetres across reads back within that rounding.
    ///
    /// Each value is brought within [`MIN_RATIO`, `MAX_RATIO`] first, one
    /// that is no number falling back to its default, as the live state
    /// always holds them: either form then reads back.
    pub fn store(cfg: &mut RenderConfig, room: [f32; 3], rear: f32, lower: f32) {
        let ([w, l, h], [rear, lower]) = bounded(room, rear, lower);
        let radius = radius(cfg);
        if reloads_in_metres(radius, w, [l, h, rear, lower]) {
            cfg.room_width_m = Some(metres(w * 2.0, radius));
            cfg.room_front_m = Some(metres(l, radius));
            cfg.room_height_m = Some(metres(h, radius));
            cfg.room_rear_m = Some(metres(rear, radius));
            cfg.room_lower_m = Some(metres(lower, radius));
            cfg.room_ratio = None;
            cfg.room_ratio_rear = None;
            cfg.room_ratio_lower = None;
            // The width in metres is the scale from here on.
            cfg.room_scale_m = None;
        } else {
            cfg.room_ratio = Some(format!("{w},{l},{h}"));
            cfg.room_ratio_rear = Some(rear);
            cfg.room_ratio_lower = Some(lower);
            cfg.room_scale_m = Some(radius);
            cfg.room_width_m = None;
            cfg.room_front_m = None;
            cfg.room_height_m = None;
            cfg.room_rear_m = None;
            cfg.room_lower_m = None;
        }
    }

    /// [`store`] for a section that stores no room scale and is to keep none:
    /// the room in its ratio keys alone, without metres or `room_scale_m`,
    /// so that each layout the section plays on keeps its own radius. For a
    /// save made while the layout in use only stands in for the section's
    /// (`SubstituteLayout`), whose radius is not the section's to keep.
    pub fn store_unscaled(cfg: &mut RenderConfig, room: [f32; 3], rear: f32, lower: f32) {
        let ([w, l, h], [rear, lower]) = bounded(room, rear, lower);
        cfg.room_ratio = Some(format!("{w},{l},{h}"));
        cfg.room_ratio_rear = Some(rear);
        cfg.room_ratio_lower = Some(lower);
        cfg.room_scale_m = None;
        cfg.room_width_m = None;
        cfg.room_front_m = None;
        cfg.room_height_m = None;
        cfg.room_rear_m = None;
        cfg.room_lower_m = None;
    }

    /// Each value of a room within [`MIN_RATIO`, `MAX_RATIO`], one that is no
    /// number falling back to its default, as the live state holds them.
    fn bounded([w, l, h]: [f32; 3], rear: f32, lower: f32) -> ([f32; 3], [f32; 2]) {
        let bounded = |value: f32, default: f32| {
            if value.is_finite() { value } else { default }.clamp(MIN_RATIO, MAX_RATIO)
        };
        let [w, l, h] = [bounded(w, 1.0), bounded(l, 2.0), bounded(h, 1.0)];
        ([w, l, h], [bounded(rear, l), bounded(lower, DEFAULT_LOWER)])
    }

    /// Whether a room stored in metres at `radius` loads back as it is: the
    /// re-based scale (`width × radius`) within the room-scale bounds and
    /// every other extent over the width within [`MIN_RATIO`, `MAX_RATIO`].
    fn reloads_in_metres(radius: f32, width: f32, extents: [f32; 4]) -> bool {
        let scale = f64::from(width) * f64::from(radius);
        let scales =
            f64::from(crate::config::MIN_ROOM_SCALE_M)..=f64::from(crate::config::MAX_ROOM_SCALE_M);
        let ratios = f64::from(MIN_RATIO)..=f64::from(MAX_RATIO);
        scales.contains(&scale)
            && extents
                .iter()
                .all(|&extent| ratios.contains(&(f64::from(extent) / f64::from(width))))
    }

    /// Store the centre blend (always written, the default included).
    pub fn store_center_blend(cfg: &mut RenderConfig, center_blend: f32) {
        cfg.room_ratio_center_blend = Some(round6(center_blend));
    }
}

#[cfg(test)]
mod tests {
    use crate::config::RenderConfig;

    /// An off is written out whenever the config would otherwise be read
    /// as on: beside a remote port, or under `OMNIPHONY_OSC_PORT`.
    #[test]
    fn an_osc_off_is_explicit_where_it_would_come_back_on() {
        use super::store_osc_enabled;
        crate::runtime_env::with_var("OMNIPHONY_OSC_PORT", None, || {
            let mut cfg = RenderConfig::default();
            store_osc_enabled(&mut cfg, false);
            assert_eq!(cfg.osc, None, "off is the default there");
            cfg.remote_control_port = Some(9443);
            store_osc_enabled(&mut cfg, false);
            assert_eq!(cfg.osc, Some(false));
            // An explicit off is kept with neither a remote port nor the
            // environment's port at save time.
            let mut explicit = RenderConfig {
                osc: Some(false),
                osc_bind: Some("0.0.0.0".into()),
                ..RenderConfig::default()
            };
            store_osc_enabled(&mut explicit, false);
            assert_eq!(explicit.osc, Some(false), "the user's off stays");
        });
        crate::runtime_env::with_var("OMNIPHONY_OSC_PORT", Some("9100"), || {
            let mut cfg = RenderConfig::default();
            store_osc_enabled(&mut cfg, false);
            assert_eq!(cfg.osc, Some(false), "the environment's port");
        });
    }
    use crate::live_params::HrirUpdateLattice;

    #[test]
    fn hrir_lattice_round_trips_and_omits_the_default() {
        let mut cfg = RenderConfig::default();
        super::hrir_update_lattice::store(&mut cfg, HrirUpdateLattice::Coarse);
        assert_eq!(
            super::hrir_update_lattice::get(&cfg),
            Some(HrirUpdateLattice::Coarse)
        );
        super::hrir_update_lattice::store(&mut cfg, HrirUpdateLattice::Exact);
        assert_eq!(super::hrir_update_lattice::get(&cfg), None);
        assert!(
            cfg.binaural
                .as_ref()
                .is_none_or(|b| b.hrir_update_lattice.is_none()),
            "the default must not be written to the file"
        );
    }

    /// Storing the default into a config with no binaural section must not
    /// create one — an empty `binaural: {}` block in every saved file.
    #[test]
    fn hrir_lattice_default_does_not_materialise_the_section() {
        let mut cfg = RenderConfig::default();
        super::hrir_update_lattice::store(&mut cfg, HrirUpdateLattice::Exact);
        assert!(cfg.binaural.is_none());
    }

    #[test]
    fn store_non_default_sets_some() {
        let mut cfg = RenderConfig::default();
        super::vbap_distance_res::store(&mut cfg, 12);
        assert_eq!(cfg.vbap_distance_res, Some(12));
    }

    #[test]
    fn store_default_clears_to_none() {
        let mut cfg = RenderConfig {
            vbap_distance_res: Some(12),
            ..Default::default()
        };
        super::vbap_distance_res::store(&mut cfg, super::vbap_distance_res::DEFAULT);
        assert_eq!(cfg.vbap_distance_res, None);
    }

    #[test]
    fn get_round_trips_through_store() {
        let mut cfg = RenderConfig::default();
        assert_eq!(super::vbap_distance_res::get(&cfg), None);
        super::vbap_distance_res::store(&mut cfg, 5);
        assert_eq!(super::vbap_distance_res::get(&cfg), Some(5));
    }

    /// CLI and live writers now share `store`, so feeding the same value from
    /// either path must yield an identical config field (parity guard).
    #[test]
    fn cli_and_live_writers_agree() {
        let mut from_cli = RenderConfig::default();
        let mut from_live = RenderConfig::default();
        super::vbap_distance_res::store(&mut from_cli, 12); // CLI: args value
        super::vbap_distance_res::store(&mut from_live, 12); // live: LiveParams value
        assert_eq!(from_cli.vbap_distance_res, from_live.vbap_distance_res);
    }

    #[test]
    fn float_field_uses_tolerance() {
        let mut cfg = RenderConfig::default();
        super::vbap_distance_max::store(&mut cfg, 2.0);
        assert_eq!(cfg.vbap_distance_max, None, "exact default cleared");
        super::vbap_distance_max::store(&mut cfg, 2.000_05);
        assert_eq!(
            cfg.vbap_distance_max, None,
            "within 1e-4 treated as default"
        );
        super::vbap_distance_max::store(&mut cfg, 3.0);
        assert_eq!(cfg.vbap_distance_max, Some(3.0));
    }

    #[test]
    fn interpolation_default_is_on_and_false_persists() {
        let mut cfg = RenderConfig::default();
        // Default (on) is not written.
        super::render_evaluation_position_interpolation::store(&mut cfg, true);
        assert_eq!(cfg.render_evaluation_position_interpolation, None);
        // Disabling it IS persisted (the previous CLI writer dropped this).
        super::render_evaluation_position_interpolation::store(&mut cfg, false);
        assert_eq!(cfg.render_evaluation_position_interpolation, Some(false));
    }

    #[test]
    fn string_field_skips_default_and_accepts_str_or_string() {
        let mut cfg = RenderConfig::default();
        super::vbap_distance_model::store(&mut cfg, "none"); // &str, == default
        assert_eq!(cfg.vbap_distance_model, None);
        super::vbap_distance_model::store(&mut cfg, "inverse-square".to_string()); // String
        assert_eq!(cfg.vbap_distance_model.as_deref(), Some("inverse-square"));
        assert_eq!(
            super::vbap_distance_model::get(&cfg).as_deref(),
            Some("inverse-square")
        );
    }
}
