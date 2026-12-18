//! The fixed-channel set: the catalogue the renderer publishes, and the
//! per-family placement built from it.
//!
//! Every input channel of a channel-based stream is either routed straight to
//! its speaker (LFE → sub) or virtualised as an object at a position. Where a
//! virtualised channel goes is the placement policy of the stream's source
//! family (`renderer::placement`, docs/placement.md): a direction on the
//! listener's sphere, a corner of the room model, or the family's own entry
//! (manual). The family's entries are a speaker layout of their own — one
//! entry per channel label — pushed live to the renderer as
//! `control/placement/layout`; `spatialize` and `gain_db` apply in every
//! mode, the pose in manual mode only.
//!
//! None of this draws. The editor above it is a table of the same channels, and
//! the markers that stand in for them at rest are published by
//! `services::virtual_bed`; both read the bed from here so they cannot disagree
//! about what it is.

use std::collections::HashMap;

use crate::model::app_state::{AppState, RoomRatio};

/// Editable fixed-channel set with its default room corner (ADM cartesian: X
/// left/right, Y rear/front, Z down/up; ear level Z = 0) and its nominal
/// direction on the sphere (azimuth, elevation), used until the renderer
/// publishes its catalogue. LFE channels default to direct because they cannot
/// be VBAP-panned. The height tier's corner is on the wall above its floor
/// speaker, 30° up in a cube; its direction is 30° over the same speaker.
/// Mirrors the renderer's catalogue (`virtual_bed::fixed_channel_catalog_json`).
const FALLBACK_BED: &[(&str, f64, f64, f64, bool, (f64, f64))] = &[
    ("L", -1.0, 1.0, 0.0, true, (-30.0, 0.0)),
    ("R", 1.0, 1.0, 0.0, true, (30.0, 0.0)),
    ("C", 0.0, 1.0, 0.0, true, (0.0, 0.0)),
    ("LFE", 0.0, 1.0, 0.0, false, (0.0, 0.0)),
    ("Ls", -1.0, 0.0, 0.0, true, (-110.0, 0.0)),
    ("Rs", 1.0, 0.0, 0.0, true, (110.0, 0.0)),
    ("Lb", -1.0, -1.0, 0.0, true, (-135.0, 0.0)),
    ("Rb", 1.0, -1.0, 0.0, true, (135.0, 0.0)),
    ("TFL", -1.0, 1.0, 1.0, true, (-45.0, 45.0)),
    ("TFR", 1.0, 1.0, 1.0, true, (45.0, 45.0)),
    ("TBL", -1.0, -1.0, 1.0, true, (-135.0, 45.0)),
    ("TBR", 1.0, -1.0, 1.0, true, (135.0, 45.0)),
    ("Lsc", -0.5, 1.0, 0.0, true, (-15.0, 0.0)),
    ("Rsc", 0.5, 1.0, 0.0, true, (15.0, 0.0)),
    ("Cb", 0.0, -1.0, 0.0, true, (180.0, 0.0)),
    ("Lsd", -1.0, -0.5, 0.0, true, (-120.0, 0.0)),
    ("Rsd", 1.0, -0.5, 0.0, true, (120.0, 0.0)),
    ("Lw", -1.0, 0.5, 0.0, true, (-60.0, 0.0)),
    ("Rw", 1.0, 0.5, 0.0, true, (60.0, 0.0)),
    ("LFE2", 0.0, 1.0, 0.0, false, (0.0, 0.0)),
    ("TSL", -1.0, 0.0, 1.0, true, (-90.0, 45.0)),
    ("TSR", 1.0, 0.0, 1.0, true, (90.0, 45.0)),
    ("TC", 0.0, 0.0, 1.0, true, (0.0, 90.0)),
    ("TFC", 0.0, 1.0, 1.0, true, (0.0, 45.0)),
    ("Lh", -1.0, 1.0, 0.8165, true, (-30.0, 30.0)),
    ("Rh", 1.0, 1.0, 0.8165, true, (30.0, 30.0)),
    ("Ch", 0.0, 1.0, 0.5774, true, (0.0, 30.0)),
    ("Lhs", -1.0, 0.0, 0.5774, true, (-110.0, 30.0)),
    ("Rhs", 1.0, 0.0, 0.5774, true, (110.0, 30.0)),
];

// ---------------------------------------------------------------------------
// Families and modes
// ---------------------------------------------------------------------------

/// A source family, by the name the renderer publishes
/// (`placementFamilies`). Studio knows no format by name: the renderer's
/// table holds its own families and the loaded bridge's, and this only
/// carries one of those names — plus the generic family, the base the others
/// inherit from, which every renderer has.
///
/// Names are interned (a handful per process, kept for its life), so a
/// family stays `Copy` and comparing two is cheap.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Family(&'static str);

impl Default for Family {
    fn default() -> Self {
        Self::GENERIC
    }
}

impl Family {
    pub const GENERIC: Family = Family("generic");

    /// The family of that name, case-insensitive.
    pub fn named(name: &str) -> Self {
        static NAMES: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
        let name = name.trim();
        if name.eq_ignore_ascii_case(Self::GENERIC.0) {
            return Self::GENERIC;
        }
        let mut names = NAMES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(known) = names.iter().find(|known| known.eq_ignore_ascii_case(name)) {
            return Self(known);
        }
        let interned: &'static str = Box::leak(name.to_ascii_lowercase().into_boxed_str());
        names.push(interned);
        Self(interned)
    }

    /// The wire name, as the renderer's controls and snapshot spell it.
    pub fn as_str(self) -> &'static str {
        self.0
    }

    pub fn is_generic(self) -> bool {
        self == Self::GENERIC
    }
}

/// The families to offer, in the renderer's order: its `placementFamilies`,
/// else (a renderer from before the list) the families its `placement`
/// block reports, generic first; offline, the generic family alone.
pub fn families(app: &AppState) -> Vec<Family> {
    if let Some(names) = app.live_options.placement_families.as_ref() {
        return names.iter().map(|name| Family::named(name)).collect();
    }
    let mut families = vec![Family::GENERIC];
    if let Some(blocks) = app
        .live_options
        .placement
        .as_ref()
        .and_then(|p| p.as_object())
    {
        families.extend(
            blocks
                .keys()
                .map(|name| Family::named(name))
                .filter(|family| !family.is_generic()),
        );
    }
    families
}

/// What to call a family: the renderer's label for it (the bridge's, for
/// a bridge family), the name when it states none. The generic family is
/// Studio's own word, translated.
pub fn family_label(app: &AppState, family: Family) -> String {
    if family.is_generic() {
        return crate::i18n::t("placement.family.generic").to_owned();
    }
    placement_block(app, family)
        .and_then(|block| block.get("label"))
        .and_then(|label| label.as_str())
        .filter(|label| !label.trim().is_empty())
        .unwrap_or(family.as_str())
        .to_owned()
}

/// The mode a family runs in on speakers when neither it nor the generic
/// family sets one, as the renderer reports it (`defaultMode`): room when it
/// says nothing.
fn default_mode(app: &AppState, family: Family) -> PlacementMode {
    placement_block(app, family)
        .and_then(|block| block.get("defaultMode"))
        .and_then(|mode| mode.as_str())
        .and_then(PlacementMode::parse)
        .unwrap_or(PlacementMode::Room)
}

/// How a family's fixed channels are placed (`renderer::placement::PlacementMode`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum PlacementMode {
    Sphere,
    Room,
    Manual,
}

impl PlacementMode {
    pub const ALL: [PlacementMode; 3] = [Self::Sphere, Self::Room, Self::Manual];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sphere => "sphere",
            Self::Room => "room",
            Self::Manual => "manual",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        Self::ALL
            .into_iter()
            .find(|m| m.as_str().eq_ignore_ascii_case(s))
    }

    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::Sphere => "placement.mode.sphere",
            Self::Room => "placement.mode.room",
            Self::Manual => "placement.mode.manual",
        }
    }
}

/// Why a family runs in the mode it does (`modeSource`), in the order the
/// renderer's rule looks (`renderer::placement::PlacementState::resolve_mode`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ModeSource {
    /// The family's own choice.
    Own,
    /// The generic family's choice, inherited.
    Generic,
    /// Nobody chose, and the output is headphones: Sphere.
    Headphones,
    /// Nobody chose, and the output is speakers: the family's default.
    Family,
}

/// Whose entries a family uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LayoutSource {
    /// Its own.
    Own,
    /// The generic family's, inherited.
    Generic,
    /// Nobody's: the defaults (LFE direct, unity trims).
    None,
}

/// One family's placement, as the renderer reports it, with the inheritance
/// resolved here by the renderer's own rule — so an offline Studio, or one
/// whose edit has not been echoed yet, shows the same answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FamilyPlacement {
    /// The family's own mode, `None` when it inherits.
    pub own_mode: Option<PlacementMode>,
    pub effective_mode: PlacementMode,
    pub mode_source: ModeSource,
    pub layout_source: LayoutSource,
}

fn placement_block<'a>(app: &'a AppState, family: Family) -> Option<&'a serde_json::Value> {
    app.live_options
        .placement
        .as_ref()?
        .get(family.as_str())
        .filter(|v| v.is_object())
}

fn own_mode(app: &AppState, family: Family) -> Option<PlacementMode> {
    placement_block(app, family)?
        .get("mode")
        .and_then(|m| m.as_str())
        .and_then(PlacementMode::parse)
}

fn own_speakers(app: &AppState, family: Family) -> Option<&Vec<serde_json::Value>> {
    placement_block(app, family)?
        .get("layout")?
        .get("speakers")?
        .as_array()
}

/// Whether the renderer defaults a family nobody chose a mode for by output
/// (Sphere on headphones): it says why a family runs in its mode
/// (`modeSource`). A renderer from before that gives every such family its
/// `defaultMode`, headphones included, and Studio must show and edit what
/// that renderer plays.
fn resolves_by_output(app: &AppState, family: Family) -> bool {
    placement_block(app, family).is_some_and(|block| block.get("modeSource").is_some())
}

pub fn family_placement(app: &AppState, family: Family) -> FamilyPlacement {
    let own = own_mode(app, family);
    let headphones = app
        .binaural
        .as_ref()
        .and_then(|b| b.get("outputMode"))
        .and_then(|v| v.as_str())
        == Some("binaural");
    let (effective_mode, mode_source) = match (own, own_mode(app, Family::GENERIC)) {
        (Some(mode), _) => (mode, ModeSource::Own),
        (None, Some(mode)) => (mode, ModeSource::Generic),
        (None, None) if headphones && resolves_by_output(app, family) => {
            (PlacementMode::Sphere, ModeSource::Headphones)
        }
        (None, None) => (default_mode(app, family), ModeSource::Family),
    };
    let layout_source = if own_speakers(app, family).is_some() {
        LayoutSource::Own
    } else if own_speakers(app, Family::GENERIC).is_some() || legacy_bed_speakers(app).is_some() {
        LayoutSource::Generic
    } else {
        LayoutSource::None
    };
    FamilyPlacement {
        own_mode: own,
        effective_mode,
        mode_source,
        layout_source,
    }
}

/// The entries a family uses: its own, else the generic family's, else the
/// legacy single bed a renderer from before placement reports.
pub fn family_speakers(app: &AppState, family: Family) -> Option<&Vec<serde_json::Value>> {
    own_speakers(app, family)
        .or_else(|| own_speakers(app, Family::GENERIC))
        .or_else(|| legacy_bed_speakers(app))
}

fn legacy_bed_speakers(app: &AppState) -> Option<&Vec<serde_json::Value>> {
    app.live_options
        .virtual_bed
        .as_ref()?
        .get("speakers")?
        .as_array()
}

/// The family of the stream the renderer is rendering, if a fixed-channel
/// stream is playing (`fixedChannelProcessing.family`).
pub fn playing_family(app: &AppState) -> Option<Family> {
    let processing = app.live_options.fixed_channel_processing.as_ref()?;
    let stream = processing.get("stream").and_then(|s| s.as_str())?;
    if stream == "idle" {
        return None;
    }
    processing
        .get("family")
        .and_then(|f| f.as_str())
        .map(Family::named)
}

/// Normalise a channel name exactly like `bridge_api::labels`: drop whitespace,
/// `_` and `-`, then uppercase. "Top Front Left", "top_front-left" and "TFL"
/// all become "TOPFRONTLEFT".
pub fn normalize_channel_name(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != '-')
        .flat_map(char::to_uppercase)
        .collect()
}

/// One channel of the catalogue, with the pose it defaults to.
#[derive(Clone, Debug)]
pub struct Base {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub spatialize: bool,
    /// The nominal direction of the channel on the listener's sphere,
    /// `(azimuth, elevation)`: where sphere mode puts it when the format
    /// declares nothing. `None` for a channel the catalogue does not know.
    pub sphere: Option<(f64, f64)>,
}

/// The renderer-published fixed-channel catalogue, digested once.
///
/// The renderer publishes it at start-up and then keeps it static, so this is
/// rebuilt only when the array actually changes: the alias lookup runs once per
/// list row per frame, and rebuilding a hash map to answer it would be churn.
#[derive(Default)]
pub struct ChannelCatalog {
    /// What the digest was built from: entry count and first label.
    key: (usize, String),
    /// Normalised spelling → canonical label, from each entry's aliases.
    by_spelling: HashMap<String, String>,
    /// Canonical order, the common 7.1.4 set first.
    order: Vec<String>,
    /// The published bases, or the fallback bed when nothing is published.
    bases: Vec<Base>,
}

impl ChannelCatalog {
    /// Canonical channel key for any spelling the renderer accepts.
    pub fn canonical(&self, app: &AppState, name: &str) -> Option<String> {
        let norm = normalize_channel_name(name);
        if norm.is_empty() {
            return None;
        }
        if let Some(label) = self.by_spelling.get(&norm) {
            return Some(label.clone());
        }
        // A label the renderer knows about but left out of its alias table:
        // match the published lists directly before giving up.
        let published = app
            .live_options
            .fixed_channel_processing
            .as_ref()
            .and_then(|p| p.get("labels"))
            .and_then(|l| l.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .chain(
                families(app)
                    .into_iter()
                    .flat_map(|family| own_speakers(app, family).into_iter().flatten())
                    .chain(legacy_bed_speakers(app).into_iter().flatten())
                    .filter_map(|s| s.get("name").and_then(|v| v.as_str())),
            )
            .find(|label| normalize_channel_name(label) == norm);
        if let Some(label) = published {
            return Some(label.trim().to_owned());
        }
        // Offline last resort: the canonical fallback names still resolve,
        // their aliases wait for the renderer.
        FALLBACK_BED
            .iter()
            .find(|(name, ..)| normalize_channel_name(name) == norm)
            .map(|(name, ..)| (*name).to_owned())
    }

    /// The catalogue's own pose for a channel, if it publishes one.
    pub fn base(&self, name: &str) -> Option<&Base> {
        self.bases.iter().find(|b| b.name == name)
    }

    /// Rank in the canonical order, for sorting the objects list by the classic
    /// channel order instead of alphabetically.
    pub fn rank(&self, app: &AppState, name: &str) -> Option<usize> {
        let key = self.canonical(app, name)?;
        self.order.iter().position(|label| *label == key)
    }
}

// ---------------------------------------------------------------------------
// The editable channel set
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CoordMode {
    Cartesian,
    Polar,
}

impl CoordMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CoordMode::Cartesian => "cartesian",
            CoordMode::Polar => "polar",
        }
    }
}

/// One channel as the editor holds it. Both representations are kept in step on
/// every edit, so changing one cartesian axis cannot drift the others through a
/// polar round-trip.
#[derive(Clone, Debug)]
pub struct Channel {
    pub name: String,
    pub coord_mode: CoordMode,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub azimuth: f64,
    pub elevation: f64,
    pub distance: f64,
    pub spatialize: bool,
    pub gain_db: f64,
}

/// Polar → ADM normalised cartesian, exactly like the speaker editor: the room
/// warp is inverted, a position past a wall first drawn back along its own
/// line so that the angle survives (the renderer's `angles_to_normalized`;
/// a measured room can be lower than the entry's radius). "Norm" is the ADM
/// position, not a raw axis swizzle.
pub fn polar_to_adm(room: &RoomRatio, azimuth: f64, elevation: f64, distance: f64) -> [f64; 3] {
    use omniphony_geometry::f64 as g;
    let (x, y, z) = g::from_spherical(azimuth, elevation, distance);
    if room.sphere {
        // The sphere reading hears every position through its own mapping:
        // the pose is the room position it hears at this angle (the
        // renderer's `OutputWarp::Sphere`).
        return g::inverse_sphere_reading_direction([x, y, z]);
    }
    g::inverse_room_scaled_direction(
        [x, y, z],
        [room.width, room.length, room.height],
        room.rear,
        room.lower,
        room.center_blend,
    )
}

/// ADM normalised cartesian → polar, through the same scene round-trip: the
/// room warp is re-applied, then the spherical form derived.
pub fn adm_to_polar(room: &RoomRatio, adm: [f64; 3]) -> (f64, f64, f64) {
    use omniphony_geometry::f64 as g;
    if room.sphere {
        // Where the sphere reading hears the position, at its distance to
        // the room's surface: the radius `polar_to_adm` takes back.
        let read = g::sphere_reading(adm);
        let (az, el, _) = g::to_spherical(read[0], read[1], read[2]);
        let reach = adm[0].abs().max(adm[1].abs()).max(adm[2].abs());
        return (az, el, reach.max(0.01));
    }
    let scaled = g::room_scaled_position(
        adm,
        [room.width, room.length, room.height],
        room.rear,
        room.lower,
        room.center_blend,
    );
    let (az, el, dist) = g::to_spherical(scaled[0], scaled[1], scaled[2]);
    (az, el, dist.max(0.01))
}

/// The polar radius of `adm` in metres: what the polar table's metre field
/// shows, and takes back as `metres / scale_m` for [`polar_to_adm`]. It is
/// the radius [`adm_to_polar`] gives, at the frame's scale: the length of
/// the room-warped position, or, under the sphere reading, the distance to
/// the room's surface, which is the distance the binaural stage's cues
/// measure. The length of [`adm_to_meters`] is the first only: under the
/// sphere reading it is the room position's, and a field showing it read
/// 0.71 m for the 0.50 m just typed into it.
pub fn adm_polar_distance_m(room: &RoomRatio, adm: [f64; 3], scale_m: f64) -> f64 {
    if room.sphere {
        return adm_to_polar(room, adm).2 * scale_m;
    }
    let metres = adm_to_meters(room, adm, scale_m);
    (metres[0] * metres[0] + metres[1] * metres[1] + metres[2] * metres[2]).sqrt()
}

/// Normalised ADM → Omniphony-axis metres, honouring the room geometry.
pub fn adm_to_meters(room: &RoomRatio, adm: [f64; 3], scale_m: f64) -> [f64; 3] {
    use omniphony_geometry::f64 as g;
    let scaled = g::room_scaled_position(
        adm,
        [room.width, room.length, room.height],
        room.rear,
        room.lower,
        room.center_blend,
    );
    [
        scaled[0] * scale_m,
        scaled[1] * scale_m,
        scaled[2] * scale_m,
    ]
}

/// The inverse of [`adm_to_meters`].
pub fn meters_to_adm(room: &RoomRatio, meters: [f64; 3], scale_m: f64) -> [f64; 3] {
    use omniphony_geometry::f64 as g;
    let scale = scale_m.max(0.001);
    g::inverse_room_scaled_position(
        [meters[0] / scale, meters[1] / scale, meters[2] / scale],
        [room.width, room.length, room.height],
        room.rear,
        room.lower,
        room.center_blend,
    )
}

/// The room model's channel: the catalogue corner, cartesian.
pub fn default_entry(room: &RoomRatio, base: &Base) -> Channel {
    let (azimuth, elevation, distance) = adm_to_polar(room, [base.x, base.y, base.z]);
    Channel {
        name: base.name.clone(),
        coord_mode: CoordMode::Cartesian,
        x: base.x,
        y: base.y,
        z: base.z,
        azimuth,
        elevation,
        distance,
        spatialize: base.spatialize,
        gain_db: 0.0,
    }
}

/// The sphere model's channel: the nominal direction, polar, at unit
/// distance — or the room corner when the catalogue gives no direction.
fn sphere_entry(room: &RoomRatio, base: &Base) -> Channel {
    let Some((azimuth, elevation)) = base.sphere else {
        return default_entry(room, base);
    };
    let [x, y, z] = polar_to_adm(room, azimuth, elevation, 1.0);
    Channel {
        name: base.name.clone(),
        coord_mode: CoordMode::Polar,
        x,
        y,
        z,
        azimuth,
        elevation,
        distance: 1.0,
        spatialize: base.spatialize,
        gain_db: 0.0,
    }
}

/// The channel as the family's `mode` renders it: manual reads the entry's
/// pose ([`read_entry`]); room and sphere take the model's pose and only the
/// entry's routing and trim.
fn channel_in_mode(
    room: &RoomRatio,
    base: &Base,
    entry: Option<&serde_json::Value>,
    mode: PlacementMode,
) -> Channel {
    match mode {
        PlacementMode::Manual => read_entry(room, base, entry),
        PlacementMode::Room | PlacementMode::Sphere => {
            let mut channel = match mode {
                PlacementMode::Sphere => sphere_entry(room, base),
                _ => default_entry(room, base),
            };
            if let Some(entry) = entry {
                if let Some(spatialize) =
                    entry.get("spatialize").and_then(serde_json::Value::as_bool)
                {
                    channel.spatialize = spatialize;
                }
                if let Some(gain) = entry.get("gain_db").and_then(serde_json::Value::as_f64) {
                    channel.gain_db = (gain * 10.0).round() / 10.0;
                }
            }
            channel
        }
    }
}

/// Read a configured entry as a manual-mode channel, falling back to the room
/// corner when it cannot be parsed.
fn read_entry(room: &RoomRatio, base: &Base, entry: Option<&serde_json::Value>) -> Channel {
    let Some(entry) = entry else {
        return default_entry(room, base);
    };
    let number = |key: &str| entry.get(key).and_then(serde_json::Value::as_f64);
    let gain_db = number("gain_db").map_or(0.0, |g| (g * 10.0).round() / 10.0);
    let spatialize = entry
        .get("spatialize")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let cartesian = entry
        .get("coord_mode")
        .and_then(|m| m.as_str())
        .is_some_and(|m| m.eq_ignore_ascii_case("cartesian"));
    if cartesian && let Some(x) = number("x") {
        let adm = [x, number("y").unwrap_or(0.0), number("z").unwrap_or(0.0)];
        let (azimuth, elevation, distance) = adm_to_polar(room, adm);
        return Channel {
            name: base.name.clone(),
            coord_mode: CoordMode::Cartesian,
            x: adm[0],
            y: adm[1],
            z: adm[2],
            azimuth,
            elevation,
            distance,
            spatialize,
            gain_db,
        };
    }
    if let Some(azimuth) = number("azimuth") {
        let elevation = number("elevation").unwrap_or(0.0);
        let distance = number("distance").filter(|d| *d > 0.0).unwrap_or(1.0);
        let adm = polar_to_adm(room, azimuth, elevation, distance);
        return Channel {
            name: base.name.clone(),
            coord_mode: CoordMode::Polar,
            x: adm[0],
            y: adm[1],
            z: adm[2],
            azimuth,
            elevation,
            distance,
            spatialize,
            gain_db,
        };
    }
    default_entry(room, base)
}

/// The full editable set of one family, as its effective mode renders it: the
/// catalogue's channels, with the family's entries applied (routing and trim
/// in every mode, the pose in manual mode), plus any channel the entries or
/// the stream mention that the catalogue does not.
pub fn effective_channels_for(
    catalog: &ChannelCatalog,
    app: &AppState,
    family: Family,
) -> Vec<Channel> {
    // The room a pose is read in: the one the output renders in and the
    // scene draws in (`AppState::display_room`), so a polar entry on the
    // direct headphone path lands on its angle rather than being
    // pre-compensated for a warp that path does not apply (#783's rule).
    let room = app.display_room();
    let room = &room;
    let mode = family_placement(app, family).effective_mode;
    let mut bases = catalog.bases.clone();
    let add_base = |name: &str, source: Option<&serde_json::Value>, bases: &mut Vec<Base>| {
        let key = catalog
            .canonical(app, name)
            .unwrap_or_else(|| name.trim().to_owned());
        if key.is_empty()
            || bases
                .iter()
                .any(|b| catalog.canonical(app, &b.name).as_deref() == Some(key.as_str()))
        {
            return;
        }
        let number = |k: &str| {
            source
                .and_then(|s| s.get(k))
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0)
        };
        bases.push(Base {
            name: key,
            x: number("x"),
            y: number("y"),
            z: number("z"),
            spatialize: source
                .and_then(|s| s.get("spatialize"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            sphere: None,
        });
    };
    if let Some(speakers) = family_speakers(app, family) {
        for entry in speakers {
            if let Some(name) = entry.get("name").and_then(|v| v.as_str()) {
                add_base(name, Some(entry), &mut bases);
            }
        }
    }
    if let Some(labels) = app
        .live_options
        .fixed_channel_processing
        .as_ref()
        .and_then(|p| p.get("labels"))
        .and_then(|l| l.as_array())
    {
        for label in labels.iter().filter_map(|v| v.as_str()) {
            add_base(label, None, &mut bases);
        }
    }
    let configured = family_speakers(app, family);
    bases
        .iter()
        .map(|base| {
            let key = catalog
                .canonical(app, &base.name)
                .unwrap_or_else(|| base.name.clone());
            let match_entry = configured.and_then(|speakers| {
                speakers.iter().find(|s| {
                    s.get("name")
                        .and_then(|v| v.as_str())
                        .and_then(|n| catalog.canonical(app, n))
                        .as_deref()
                        == Some(key.as_str())
                })
            });
            channel_in_mode(room, base, match_entry, mode)
        })
        .collect()
}

/// The wire payload: each channel ships the block matching its own coord mode,
/// exactly like the speaker editor. Forcing polar here would replace a cartesian
/// edit with a Studio-side conversion the renderer does not make, and the
/// channel would land at the polar-derived spot instead.
pub fn build_layout_payload(app: &AppState, channels: &[Channel]) -> serde_json::Value {
    let radius = app
        .live_options
        .virtual_bed
        .as_ref()
        .and_then(|b| b.get("radius_m"))
        .and_then(serde_json::Value::as_f64)
        .filter(|r| *r > 0.0)
        .unwrap_or(1.0);
    let speakers: Vec<serde_json::Value> = channels
        .iter()
        .map(|c| {
            let mut entry = serde_json::json!({
                "name": c.name,
                "coord_mode": c.coord_mode.as_str(),
                "spatialize": c.spatialize,
            });
            let map = entry.as_object_mut().expect("object");
            match c.coord_mode {
                CoordMode::Cartesian => {
                    map.insert("x".into(), c.x.clamp(-1.0, 1.0).into());
                    map.insert("y".into(), c.y.clamp(-1.0, 1.0).into());
                    map.insert("z".into(), c.z.clamp(-1.0, 1.0).into());
                }
                CoordMode::Polar => {
                    map.insert("azimuth".into(), c.azimuth.into());
                    map.insert("elevation".into(), c.elevation.into());
                    map.insert("distance".into(), c.distance.max(0.01).into());
                }
            }
            let gain_db = (c.gain_db * 10.0).round() / 10.0;
            if gain_db != 0.0 {
                map.insert("gain_db".into(), gain_db.into());
            }
            entry
        })
        .collect();
    serde_json::json!({ "radius_m": radius, "speakers": speakers })
}
impl ChannelCatalog {
    /// Rebuild the digest when the renderer's array has changed.
    ///
    /// The renderer publishes the catalogue at start-up and then keeps it
    /// static, so this returns early on the common pass: the alias lookup runs
    /// once per list row per frame, and rebuilding a hash map to answer it
    /// would be churn.
    pub fn refresh(&mut self, app: &AppState) {
        let entries = app
            .live_options
            .fixed_channel_catalog
            .as_ref()
            .and_then(|c| c.as_array());
        let key = (
            entries.map_or(0, Vec::len),
            entries
                .and_then(|e| e.first())
                .and_then(|e| e.get("label"))
                .and_then(|l| l.as_str())
                .unwrap_or_default()
                .to_owned(),
        );
        if self.key == key && (key.0 > 0 || !self.bases.is_empty()) {
            return;
        }
        let entries = entries.cloned().unwrap_or_default();
        let mut by_spelling = HashMap::new();
        let mut order = Vec::new();
        let mut bases = Vec::new();
        for entry in &entries {
            let Some(label) = entry
                .get("label")
                .and_then(|l| l.as_str())
                .map(str::trim)
                .filter(|l| !l.is_empty())
            else {
                continue;
            };
            by_spelling.insert(normalize_channel_name(label), label.to_owned());
            for alias in entry
                .get("aliases")
                .and_then(|a| a.as_array())
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str())
            {
                let norm = normalize_channel_name(alias);
                if !norm.is_empty() {
                    by_spelling.insert(norm, label.to_owned());
                }
            }
            order.push(label.to_owned());
            let number = |k: &str| {
                entry
                    .get(k)
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0)
            };
            let sphere = entry
                .get("azimuth")
                .and_then(serde_json::Value::as_f64)
                .map(|azimuth| {
                    let elevation = entry
                        .get("elevation")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0);
                    (azimuth, elevation)
                });
            bases.push(Base {
                name: label.to_owned(),
                x: number("x"),
                y: number("y"),
                z: number("z"),
                spatialize: entry
                    .get("spatialize")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true),
                sphere,
            });
        }
        if bases.is_empty() {
            bases = FALLBACK_BED
                .iter()
                .map(|(name, x, y, z, spatialize, sphere)| Base {
                    name: (*name).to_owned(),
                    x: *x,
                    y: *y,
                    z: *z,
                    spatialize: *spatialize,
                    sphere: Some(*sphere),
                })
                .collect();
            order = bases.iter().map(|b| b.name.clone()).collect();
        }
        *self = ChannelCatalog {
            key,
            by_spelling,
            order,
            bases,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room() -> RoomRatio {
        RoomRatio {
            width: 1.0,
            length: 2.0,
            height: 1.0,
            rear: 1.0,
            lower: 0.5,
            center_blend: 0.5,
            scale_m: 1.5,
            sphere: false,
            direct: false,
        }
    }

    #[test]
    fn spellings_normalise_the_way_the_renderers_label_table_does() {
        assert_eq!(normalize_channel_name("Top Front Left"), "TOPFRONTLEFT");
        assert_eq!(normalize_channel_name("top_front-left"), "TOPFRONTLEFT");
        assert_eq!(normalize_channel_name("tfl"), "TFL");
        assert_eq!(normalize_channel_name("  "), "");
    }

    #[test]
    fn the_catalogue_resolves_every_published_alias_to_its_canonical_label() {
        let app = AppState::new(Vec::new());
        let mut catalog = ChannelCatalog::default();
        catalog.by_spelling.insert("FL".to_owned(), "L".to_owned());
        catalog
            .by_spelling
            .insert("FRONTLEFT".to_owned(), "L".to_owned());
        catalog.order = vec!["L".to_owned(), "R".to_owned()];
        assert_eq!(catalog.canonical(&app, "front left").as_deref(), Some("L"));
        assert_eq!(catalog.canonical(&app, "FL").as_deref(), Some("L"));
        assert_eq!(catalog.rank(&app, "front-left"), Some(0));
        // Not a bed channel at all.
        assert_eq!(catalog.canonical(&app, "12"), None);
        // With no catalogue published, the canonical fallback names still
        // resolve; their aliases wait for the renderer.
        let empty = ChannelCatalog::default();
        assert_eq!(empty.canonical(&app, "lfe").as_deref(), Some("LFE"));
        assert_eq!(empty.canonical(&app, "FL"), None);
    }

    #[test]
    fn the_polar_and_cartesian_forms_are_each_others_inverse() {
        let r = room();
        for adm in [
            [0.0, 1.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.5, -0.25, 0.75],
            [0.0, 0.0, -1.0],
        ] {
            let (az, el, dist) = adm_to_polar(&r, adm);
            let back = polar_to_adm(&r, az, el, dist);
            for i in 0..3 {
                assert!((back[i] - adm[i]).abs() < 1e-6, "{adm:?} -> {back:?}");
            }
        }
    }

    /// While the renderer reads positions on the sphere (#773), a polar
    /// entry is the room position heard at its angle, as the renderer stores
    /// it: `L` at −30° is the room's front-left corner, and the top front
    /// pair its upper front corners. The readout of a room position is the
    /// angle it is heard at, at its distance to the room's surface.
    #[test]
    fn polar_entries_follow_the_sphere_reading() {
        let sphere = RoomRatio {
            sphere: true,
            ..RoomRatio::unit(1.0)
        };
        let close = |a: [f64; 3], b: [f64; 3]| {
            assert!(
                (0..3).all(|axis| (a[axis] - b[axis]).abs() < 1e-9),
                "{a:?} is not {b:?}"
            );
        };
        close(polar_to_adm(&sphere, -30.0, 0.0, 1.0), [-1.0, 1.0, 0.0]);
        close(polar_to_adm(&sphere, 45.0, 45.0, 1.0), [1.0, 1.0, 1.0]);
        close(polar_to_adm(&sphere, 135.0, 0.0, 0.5), [0.5, -0.5, 0.0]);
        // Past the surface the entry is held on it, on its angle.
        close(polar_to_adm(&sphere, -90.0, 0.0, 2.0), [-1.0, 0.0, 0.0]);
        for (az, el, distance) in [(-30.0, 0.0, 1.0), (110.0, 30.0, 1.0), (-135.0, 45.0, 0.7)] {
            let adm = polar_to_adm(&sphere, az, el, distance);
            let (az_back, el_back, distance_back) = adm_to_polar(&sphere, adm);
            assert!(
                (az_back - az).abs() < 1e-6
                    && (el_back - el).abs() < 1e-6
                    && (distance_back - distance).abs() < 1e-9,
                "{az}/{el}/{distance} read back {az_back}/{el_back}/{distance_back}"
            );
        }
        // The cube reads the same corner at 45°.
        let (az, ..) = adm_to_polar(&RoomRatio::unit(1.0), [-1.0, 1.0, 0.0]);
        assert!((az + 45.0).abs() < 1e-9);
    }

    /// The polar table's metre field reads back the metres typed into it,
    /// in every frame: the value is divided by the scale and taken as the
    /// polar radius, so what is shown must be that radius at the scale.
    /// Under the sphere reading the room position's own length is another
    /// number: 0.50 m at −30° is the room point (−0.5, 0.5, 0), 0.71 long.
    #[test]
    fn the_polar_metre_distance_reads_back_what_was_entered() {
        let frames = [
            ("unit", RoomRatio::unit(1.0)),
            ("live room", room()),
            (
                "sphere",
                RoomRatio {
                    sphere: true,
                    ..RoomRatio::unit(1.0)
                },
            ),
            (
                "sphere at 2.5 m",
                RoomRatio {
                    sphere: true,
                    ..RoomRatio::unit(2.5)
                },
            ),
        ];
        for (name, frame) in &frames {
            let scale_m = frame.scale_m;
            for (az, el, entered_m) in [(-30.0, 0.0, 0.5), (110.0, 20.0, 0.8), (45.0, 45.0, 0.3)] {
                // The field's edit: metres over the scale, as the radius.
                let adm = polar_to_adm(frame, az, el, entered_m / scale_m);
                let shown = adm_polar_distance_m(frame, adm, scale_m);
                assert!(
                    (shown - entered_m).abs() < 1e-6,
                    "{name}: {entered_m} m at {az}/{el} reads back {shown} m"
                );
            }
        }
        let sphere = &frames[2].1;
        let adm = polar_to_adm(sphere, -30.0, 0.0, 0.5);
        let room_length = (adm[0] * adm[0] + adm[1] * adm[1] + adm[2] * adm[2]).sqrt();
        assert!((room_length - 0.5f64.sqrt()).abs() < 1e-9, "{adm:?}");
    }

    /// A polar entry past a wall of a low room keeps its angle, as the
    /// renderer keeps it: the position is drawn back into the room, not
    /// clamped axis by axis (#803).
    #[test]
    fn a_polar_entry_keeps_its_angle_in_a_low_room() {
        let low = RoomRatio {
            width: 1.0,
            length: 1.2,
            height: 0.4,
            rear: 0.8,
            lower: 0.48,
            center_blend: 0.5,
            scale_m: 2.5,
            sphere: false,
            direct: false,
        };
        for (az, el) in [(-30.0, 30.0), (110.0, 30.0), (-45.0, 45.0), (-135.0, 0.0)] {
            let adm = polar_to_adm(&low, az, el, 1.0);
            assert!(
                adm.iter().all(|c| c.abs() <= 1.0 + 1e-9),
                "{az}/{el}: {adm:?}"
            );
            let (got_az, got_el, _) = adm_to_polar(&low, adm);
            assert!(
                (got_az - az).abs() < 1e-6 && (got_el - el).abs() < 1e-6,
                "{az}/{el} came back as {got_az}/{got_el}"
            );
        }
    }

    #[test]
    fn metres_carry_the_room_warp_and_convert_back_unchanged() {
        let r = room();
        let adm = [0.5, -0.25, -0.5];
        let metres = adm_to_meters(&r, adm, r.scale_m);
        // The lower half is half as deep, so a normalised -0.5 in height is
        // -0.25 of the room's own unit before the metre scale.
        assert!((metres[2] - (-0.375)).abs() < 1e-9, "{metres:?}");
        let back = meters_to_adm(&r, metres, r.scale_m);
        for i in 0..3 {
            assert!((back[i] - adm[i]).abs() < 1e-6, "{adm:?} -> {back:?}");
        }
    }

    #[test]
    fn each_channel_ships_the_block_matching_its_own_coordinate_mode() {
        let app = AppState::new(Vec::new());
        let r = room();
        let mut cartesian = default_entry(
            &r,
            &Base {
                name: "L".to_owned(),
                x: -1.0,
                y: 1.0,
                z: 0.0,
                spatialize: true,
                sphere: None,
            },
        );
        cartesian.gain_db = 0.04; // rounds to 0.0 and is then omitted
        let mut polar = default_entry(
            &r,
            &Base {
                name: "C".to_owned(),
                x: 0.0,
                y: 1.0,
                z: 0.0,
                spatialize: true,
                sphere: None,
            },
        );
        polar.coord_mode = CoordMode::Polar;
        polar.gain_db = -3.25;
        let payload = build_layout_payload(&app, &[cartesian, polar]);
        let speakers = payload["speakers"].as_array().expect("speakers");
        assert_eq!(payload["radius_m"], 1.0);
        assert_eq!(speakers[0]["coord_mode"], "cartesian");
        assert_eq!(speakers[0]["x"], -1.0);
        assert!(speakers[0].get("azimuth").is_none());
        assert!(speakers[0].get("gain_db").is_none(), "0.0 dB is not sent");
        assert_eq!(speakers[1]["coord_mode"], "polar");
        assert!(speakers[1].get("x").is_none());
        assert_eq!(speakers[1]["gain_db"], -3.3);
    }

    #[test]
    fn a_configured_entry_wins_over_the_default_and_an_unreadable_one_does_not() {
        let r = room();
        let base = Base {
            name: "Ls".to_owned(),
            x: -1.0,
            y: 0.0,
            z: 0.0,
            spatialize: true,
            sphere: None,
        };
        let configured = serde_json::json!({
            "name": "Ls", "coord_mode": "cartesian",
            "x": -0.5, "y": -0.5, "z": 0.25, "spatialize": false, "gain_db": 2.25
        });
        let channel = read_entry(&r, &base, Some(&configured));
        assert_eq!(channel.coord_mode, CoordMode::Cartesian);
        assert_eq!(channel.x, -0.5);
        assert!(!channel.spatialize);
        assert_eq!(channel.gain_db, 2.3);
        // Neither block present: back to the catalogue corner.
        let broken = serde_json::json!({ "name": "Ls", "coord_mode": "cartesian" });
        let channel = read_entry(&r, &base, Some(&broken));
        assert_eq!(channel.x, -1.0);
        assert_eq!(channel.gain_db, 0.0);
        assert!(channel.spatialize);
    }

    fn app_with_placement(placement: serde_json::Value) -> AppState {
        let mut app = AppState::new(Vec::new());
        app.live_options.placement = Some(placement);
        app
    }

    /// The renderer's rule, mirrored: on headphones a family nobody chose a
    /// mode for is on the sphere, and says why; a choice still wins.
    #[test]
    fn headphones_default_a_family_to_the_sphere() {
        let mut app = app_with_placement(serde_json::json!({
            "dolby": { "defaultMode": "room", "modeSource": "family" },
            "dts": { "defaultMode": "room", "mode": "room", "modeSource": "own" }
        }));
        let dolby = || family_placement(&app, Family::named("dolby"));
        assert_eq!(
            (dolby().effective_mode, dolby().mode_source),
            (PlacementMode::Room, ModeSource::Family)
        );
        app.binaural = Some(serde_json::json!({ "outputMode": "binaural" }));
        let dolby = family_placement(&app, Family::named("dolby"));
        assert_eq!(
            (dolby.effective_mode, dolby.mode_source),
            (PlacementMode::Sphere, ModeSource::Headphones)
        );
        let dts = family_placement(&app, Family::named("dts"));
        assert_eq!(
            (dts.effective_mode, dts.mode_source),
            (PlacementMode::Room, ModeSource::Own)
        );
    }

    /// A renderer from before the headphones default (no `modeSource`) keeps
    /// a family nobody chose for in its `defaultMode` on headphones too.
    /// Studio shows that mode, and switching to Manual starts from the room
    /// poses that renderer plays, not from the sphere.
    #[test]
    fn an_older_renderer_keeps_its_default_mode_on_headphones() {
        let entries = serde_json::json!({ "speakers": [
            { "name": "Ls", "coord_mode": "polar", "azimuth": -135.0, "elevation": 0.0, "distance": 1.0 }
        ] });
        let mut app = app_with_placement(serde_json::json!({
            "generic": { "layout": entries },
            "dolby": {
                "defaultMode": "room",
                "mode": null,
                "effectiveMode": "room",
                "layoutSource": "generic"
            }
        }));
        app.binaural = Some(serde_json::json!({ "outputMode": "binaural" }));
        let dolby = family_placement(&app, Family::named("dolby"));
        assert_eq!(
            (dolby.effective_mode, dolby.mode_source),
            (PlacementMode::Room, ModeSource::Family)
        );
        let mut catalog = ChannelCatalog::default();
        catalog.refresh(&app);
        let channels = effective_channels_for(&catalog, &app, Family::named("dolby"));
        let ls = channels.iter().find(|c| c.name == "Ls").expect("Ls");
        assert_eq!(ls.coord_mode, CoordMode::Cartesian);
        assert_eq!((ls.x, ls.y, ls.z), (-1.0, 0.0, 0.0), "the room corner");
    }

    #[test]
    fn families_inherit_the_generic_mode_and_entries() {
        let app = app_with_placement(serde_json::json!({
            "generic": {
                "mode": "manual",
                "layout": { "speakers": [
                    { "name": "Ls", "coord_mode": "polar", "azimuth": -110.0, "elevation": 0.0, "distance": 1.0 }
                ] }
            },
            "auro": { "mode": "sphere" }
        }));
        let dts = family_placement(&app, Family::named("dts"));
        assert_eq!(dts.own_mode, None);
        assert_eq!(dts.effective_mode, PlacementMode::Manual);
        assert_eq!(dts.layout_source, LayoutSource::Generic);
        let auro = family_placement(&app, Family::named("auro"));
        assert_eq!(auro.own_mode, Some(PlacementMode::Sphere));
        assert_eq!(auro.effective_mode, PlacementMode::Sphere);

        let mut catalog = ChannelCatalog::default();
        catalog.refresh(&app);
        let ls = effective_channels_for(&catalog, &app, Family::named("dts"))
            .into_iter()
            .find(|c| c.name == "Ls")
            .expect("Ls");
        assert_eq!(ls.coord_mode, CoordMode::Polar);
        assert_eq!(ls.azimuth, -110.0);
    }

    #[test]
    fn room_and_sphere_modes_take_the_model_pose_and_only_the_entry_routing() {
        let entries = serde_json::json!({ "speakers": [
            { "name": "LFE", "coord_mode": "cartesian", "x": 0.0, "y": 1.0, "z": 0.0, "spatialize": false, "gain_db": -3.0 },
            { "name": "Ls", "coord_mode": "polar", "azimuth": -135.0, "elevation": 0.0, "distance": 1.0 }
        ] });
        // No mode anywhere: the built-in default, room.
        let app = app_with_placement(serde_json::json!({ "generic": { "layout": entries } }));
        let mut catalog = ChannelCatalog::default();
        catalog.refresh(&app);
        assert_eq!(
            family_placement(&app, Family::named("dolby")).effective_mode,
            PlacementMode::Room
        );
        let channels = effective_channels_for(&catalog, &app, Family::named("dolby"));
        let ls = channels.iter().find(|c| c.name == "Ls").expect("Ls");
        assert_eq!(ls.coord_mode, CoordMode::Cartesian);
        assert_eq!(
            (ls.x, ls.y, ls.z),
            (-1.0, 0.0, 0.0),
            "the corner, not the entry"
        );
        let lfe = channels.iter().find(|c| c.name == "LFE").expect("LFE");
        assert!(!lfe.spatialize, "routing comes from the entry");
        assert_eq!(lfe.gain_db, -3.0, "so does the trim");

        // Sphere: the nominal direction, polar, entry pose ignored.
        let app = app_with_placement(serde_json::json!({
            "generic": { "layout": entries },
            "dolby": { "mode": "sphere" }
        }));
        let channels = effective_channels_for(&catalog, &app, Family::named("dolby"));
        let ls = channels.iter().find(|c| c.name == "Ls").expect("Ls");
        assert_eq!(ls.coord_mode, CoordMode::Polar);
        assert_eq!((ls.azimuth, ls.elevation), (-110.0, 0.0));
        assert!(
            ls.x < -0.9 && ls.y < 0.0,
            "left and behind: {} {}",
            ls.x,
            ls.y
        );
        assert_eq!(
            family_placement(&app, Family::named("dolby")).layout_source,
            LayoutSource::Generic
        );
    }

    /// The direct headphone path reads a pose straight off the position,
    /// so a manual polar entry is read back on its angle there: through the
    /// payload and the model, not only the coordinate helpers. The cascaded
    /// path keeps the live room's reading.
    #[test]
    fn a_manual_polar_entry_reads_back_on_its_angle_on_the_direct_path() {
        let entries = serde_json::json!({ "speakers": [
            { "name": "L", "coord_mode": "polar", "azimuth": -30.0, "elevation": 0.0, "distance": 1.0 }
        ] });
        let placement = serde_json::json!({
            "generic": { "layout": entries },
            "dolby": { "mode": "manual" }
        });
        let mut app = app_with_placement(placement.clone());
        app.room_ratio = room();
        app.binaural = Some(serde_json::json!({
            "outputMode": "binaural", "mode": "direct", "modeEffective": "direct",
            "hrirSource": "saf", "unitScaleM": 1.0,
        }));
        let mut catalog = ChannelCatalog::default();
        catalog.refresh(&app);
        let read = |app: &AppState| {
            let channels = effective_channels_for(&catalog, app, Family::named("dolby"));
            channels.into_iter().find(|c| c.name == "L").expect("L")
        };
        let l = read(&app);
        assert_eq!((l.azimuth, l.elevation, l.distance), (-30.0, 0.0, 1.0));
        assert!(
            (l.x + 0.5).abs() < 1e-6 && (l.y - 0.866).abs() < 1e-3,
            "{} {}",
            l.x,
            l.y
        );
        let (azimuth, _, distance) = adm_to_polar(&app.display_room(), [l.x, l.y, l.z]);
        assert!((azimuth + 30.0).abs() < 1e-6 && (distance - 1.0).abs() < 1e-6);

        // Serialised and read again, the same entry comes back the same.
        let channels = effective_channels_for(&catalog, &app, Family::named("dolby"));
        let payload = build_layout_payload(&app, &channels);
        let stored = payload["speakers"]
            .as_array()
            .and_then(|s| s.iter().find(|e| e["name"] == "L"))
            .expect("L stored");
        assert_eq!(
            (stored["azimuth"].as_f64(), stored["distance"].as_f64()),
            (Some(-30.0), Some(1.0))
        );
        app.live_options.placement = Some(serde_json::json!({
            "generic": { "layout": payload },
            "dolby": { "mode": "manual" }
        }));
        let again = read(&app);
        assert_eq!((again.azimuth, again.distance), (-30.0, 1.0));
        assert!((again.x - l.x).abs() < 1e-9 && (again.y - l.y).abs() < 1e-9);

        // Through the virtual room the live room's reading applies: the
        // position is pre-compensated for the warp the speaker stage undoes.
        app.binaural = Some(serde_json::json!({
            "outputMode": "binaural", "mode": "cascaded", "modeEffective": "cascaded",
            "hrirSource": "saf",
        }));
        let warped = read(&app);
        assert_eq!((warped.azimuth, warped.distance), (-30.0, 1.0));
        assert!(
            (warped.y - l.y).abs() > 0.1,
            "the live room moves it: {}",
            warped.y
        );
        let (azimuth, _, _) = adm_to_polar(&app.room_ratio, [warped.x, warped.y, warped.z]);
        assert!((azimuth + 30.0).abs() < 1e-6);
    }

    #[test]
    fn the_playing_family_comes_from_the_processing_facts() {
        let mut app = AppState::new(Vec::new());
        assert_eq!(playing_family(&app), None);
        app.live_options.fixed_channel_processing =
            Some(serde_json::json!({ "stream": "fixed", "family": "auro" }));
        assert_eq!(playing_family(&app), Some(Family::named("auro")));
        app.live_options.fixed_channel_processing =
            Some(serde_json::json!({ "stream": "idle", "family": "auro" }));
        assert_eq!(playing_family(&app), None);
        // A stream whose family the renderer's table lacks is reported as
        // the generic family it is rendered with.
        app.live_options.fixed_channel_processing =
            Some(serde_json::json!({ "stream": "fixed", "family": "generic" }));
        assert_eq!(playing_family(&app), Some(Family::GENERIC));
    }

    #[test]
    fn a_legacy_renderer_bed_still_feeds_every_family() {
        let mut app = AppState::new(Vec::new());
        app.live_options.virtual_bed = Some(serde_json::json!({ "speakers": [
            { "name": "LFE", "coord_mode": "cartesian", "x": 0.0, "y": 1.0, "z": 0.0, "spatialize": false, "gain_db": -6.0 }
        ] }));
        assert_eq!(
            family_placement(&app, Family::named("dts")).layout_source,
            LayoutSource::Generic
        );
        let mut catalog = ChannelCatalog::default();
        catalog.refresh(&app);
        let lfe = effective_channels_for(&catalog, &app, Family::named("dts"))
            .into_iter()
            .find(|c| c.name == "LFE")
            .expect("LFE");
        assert_eq!(lfe.gain_db, -6.0);
    }
}
