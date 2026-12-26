//! The system font that draws Han characters in each UI language.
//!
//! Han characters are drawn differently in Simplified Chinese and Japanese,
//! and a system ships a face for each. A generic family ("sans-serif") does
//! not care: where it lists a Chinese face, a Japanese UI drawn from it shows
//! Chinese glyph shapes, and the reverse. So the frontend installs the face
//! found here for the UI language ahead of every font it discovers later.
//!
//! Only the catalogues whose text is Han get a face: `ja` and `zh-CN`. Any
//! other language reads Han characters only in the language picker, where the
//! system's own fallback is good enough.
//!
//! Enumerating the system fonts takes from tens to hundreds of milliseconds,
//! so [`HanFaces::spawn`] does it, and finds both faces, on a thread of its
//! own when the Studio starts. Nothing is looked up again afterwards: a
//! language change only picks one of the faces already found.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use fontique::{
    Collection, CollectionOptions, FallbackKey, Language, QueryFamily, QueryFont, QueryStatus,
    Script, SourceCache, SourceCacheOptions,
};

/// A font file's bytes, shared and usually memory-mapped: what a frontend's
/// text engine takes without copying (`epaint::text::FontData::from_blob`).
pub type FontBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// One face of an installed font file.
#[derive(Clone)]
pub struct Face {
    /// Unique per face, and the name egui's own system font discovery would
    /// give it, so the same face found both ways is installed once.
    pub name: String,
    pub data: FontBytes,
    /// The face's index in a collection file (`.ttc`).
    pub index: u32,
}

/// The Han face of each Han catalogue, found once in the background.
pub struct HanFaces {
    state: Mutex<State>,
}

enum State {
    Finding(JoinHandle<Found>),
    Found(Found),
}

/// `(catalogue id, its face)` for every Han catalogue.
type Found = Vec<(&'static str, Option<Face>)>;

impl HanFaces {
    /// Start enumerating the system fonts on a thread of its own.
    pub fn spawn() -> Self {
        let state = match std::thread::Builder::new()
            .name("han-faces".into())
            .spawn(find_all)
        {
            Ok(handle) => State::Finding(handle),
            Err(err) => {
                log::warn!(
                    "[fonts] no thread to find the Han faces ({err}); using the system fallback"
                );
                State::Found(Vec::new())
            }
        };
        Self {
            state: Mutex::new(state),
        }
    }

    /// The face that draws Han text in the UI language `ui_locale` (a
    /// catalogue id, `i18n::active_locale`), or `None` when the language is
    /// not written in Han characters or the system has no usable face for it.
    ///
    /// Waits for the search if it is still running: only at startup, when the
    /// Studio starts in Japanese or Chinese, and as long as egui's own system
    /// font discovery would wait for its enumeration.
    pub fn get(&self, ui_locale: &str) -> Option<Face> {
        han_locale(ui_locale)?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let State::Finding(_) = &*state {
            let State::Finding(handle) = std::mem::replace(&mut *state, State::Found(Vec::new()))
            else {
                unreachable!()
            };
            *state = State::Found(handle.join().unwrap_or_else(|_| {
                log::warn!("[fonts] the Han face search panicked; using the system fallback");
                Vec::new()
            }));
        }
        let State::Found(found) = &*state else {
            unreachable!()
        };
        found
            .iter()
            .find(|(id, _)| *id == ui_locale)
            .and_then(|(_, face)| face.clone())
    }
}

/// The Han catalogues.
const HAN_CATALOGUES: [&str; 2] = ["ja", "zh-CN"];

fn find_all() -> Found {
    let mut collection = Collection::new(CollectionOptions {
        shared: false,
        system_fonts: true,
    });
    let mut source_cache = SourceCache::new(SourceCacheOptions::default());
    HAN_CATALOGUES
        .into_iter()
        .map(|id| {
            let han = han_locale(id).expect("a Han catalogue");
            let face = find(&mut collection, &mut source_cache, &han);
            match &face {
                Some(face) => log::info!("[fonts] Han face for {id}: {}", face.name),
                None => log::info!("[fonts] no Han face for {id}; using the system fallback"),
            }
            (id, face)
        })
        .collect()
}

/// The language's face: the system's choice for its Han fallback, moved to
/// the language's own regional variant when the system picked another
/// region's, and only if epaint can load it (the system's choice is kept
/// when the variant cannot be loaded).
fn find(
    collection: &mut Collection,
    source_cache: &mut SourceCache,
    han: &HanLocale,
) -> Option<Face> {
    let chosen = system_choice(collection, source_cache, han)?;
    let family = collection.family_name(chosen.family.0)?.to_owned();
    let variant = regional_variant(&family, han.region).and_then(|variant| {
        let font = first_with_probes(collection, source_cache, QueryFamily::Named(&variant), han)?;
        Some((variant, font))
    });
    variant
        .into_iter()
        .chain([(family, chosen)])
        .map(|(family, font)| {
            let (data, _) = font.blob.into_raw_parts();
            Face {
                name: format!("system:{family}:{}:{}", font.family.1, font.index),
                data,
                index: font.index,
            }
        })
        .find(|face| {
            let usable = loads(face, han.probes);
            if !usable {
                log::warn!("[fonts] {} cannot be loaded; skipped", face.name);
            }
            usable
        })
}

/// The font the system picks for the language's Han fallback (see [`Pick`]).
/// Fallbacks only, no generic family: the generic family is what ignores the
/// locale. fontique appends the locale-less Han fallbacks after the
/// locale's own, so a system without a face for this locale still gets one
/// with the probes.
fn system_choice(
    collection: &mut Collection,
    source_cache: &mut SourceCache,
    han: &HanLocale,
) -> Option<QueryFont> {
    let mut query = collection.query(source_cache);
    query.set_fallbacks(FallbackKey::new(HAN, Some(&han.locale)));
    let mut pick = Pick::default();
    let mut offered: Vec<QueryFont> = Vec::new();
    query.matches_with(|font| {
        let status = pick.offer(
            font.family.0,
            han.probes.iter().all(|&c| has_glyph(font, c)),
            han.foreign.iter().any(|&c| has_glyph(font, c)),
        );
        offered.push(font.clone());
        status
    });
    let chosen = pick.chosen()?;
    Some(offered.swap_remove(chosen))
}

/// The first font of `family` (its regular style first) that has the probes.
fn first_with_probes(
    collection: &mut Collection,
    source_cache: &mut SourceCache,
    family: QueryFamily<'_>,
    han: &HanLocale,
) -> Option<QueryFont> {
    let mut query = collection.query(source_cache);
    query.set_families([family]);
    let mut found = None;
    query.matches_with(|font| {
        if han.probes.iter().all(|&c| has_glyph(font, c)) {
            found = Some(font.clone());
            QueryStatus::Stop
        } else {
            QueryStatus::Continue
        }
    });
    found
}

const HAN: Script = Script::from_bytes(*b"Hani");

/// How a UI language finds its Han face.
struct HanLocale {
    /// The fontique locale to ask.
    locale: Language,
    /// The region suffix of the language's variant in a pan-CJK family that
    /// ships one per region (`Noto Sans CJK JP`, `Source Han Sans SC`).
    region: &'static str,
    /// Characters the face must have.
    probes: &'static [char],
    /// Characters a face made for this language does without, and a face
    /// for every CJK language has.
    foreign: &'static [char],
}

/// Simplified Chinese is asked as `zh-SG`, not `zh-CN`: fontique treats
/// `zh-CN` as its default Han locale, whose face is whatever the first
/// locale-less Han lookup returned, often the Japanese one (the same
/// workaround as egui_system_font_provider). Its probe `这` is a simplified
/// form a Japanese face lacks, so a system with only Japanese faces does not
/// draw a Chinese UI with boxes; `あ` keeps a Chinese-only face away from a
/// Japanese UI. The same `这` tells a Japanese face from a pan-CJK one.
fn han_locale(ui_locale: &str) -> Option<HanLocale> {
    let (tag, region, probes, foreign): (&str, _, &'static [char], &'static [char]) =
        match ui_locale {
            "ja" => ("ja", "JP", &['直', 'あ'], &['这']),
            "zh-CN" => ("zh-SG", "SC", &['直', '这'], &[]),
            _ => return None,
        };
    Some(HanLocale {
        locale: Language::parse(tag).ok()?,
        region,
        probes,
        foreign,
    })
}

/// The region suffixes of pan-CJK families shipped one per region.
const REGIONS: [&str; 5] = ["JP", "KR", "SC", "TC", "HK"];

/// `family` with its region suffix replaced by `region`, when it ends with
/// another region's: fontconfig may rank `Noto Sans CJK KR` first for every
/// CJK language, and the language's own variant is the same design.
fn regional_variant(family: &str, region: &str) -> Option<String> {
    let (stem, suffix) = family.rsplit_once(' ')?;
    (suffix != region && REGIONS.contains(&suffix)).then(|| format!("{stem} {region}"))
}

/// Which of the fonts fontique offers, in the system's order, draws the
/// language.
///
/// The first family with a font that has the probes is the system's choice
/// for the language, and the pick never leaves it: a later family is ranked
/// lower by the system, whatever it covers. Within it, a font without the
/// foreign characters wins over one with them. fontconfig keeps a family's
/// files together under one name (Droid Sans holds both DroidSansFallback, a
/// face for every CJK language, and DroidSansJapanese), and fontique offers
/// the family's fonts in its own order, so the first font with the probes is
/// not necessarily the one the system meant for the language.
struct Pick<F> {
    family: Option<F>,
    offered: usize,
    any: Option<usize>,
    specific: Option<usize>,
}

impl<F> Default for Pick<F> {
    fn default() -> Self {
        Self {
            family: None,
            offered: 0,
            any: None,
            specific: None,
        }
    }
}

impl<F: PartialEq + Copy> Pick<F> {
    fn offer(&mut self, family: F, has_probes: bool, has_foreign: bool) -> QueryStatus {
        let index = self.offered;
        self.offered += 1;
        if self.family.is_some_and(|chosen| chosen != family) {
            return QueryStatus::Stop;
        }
        if !has_probes {
            return QueryStatus::Continue;
        }
        self.family = Some(family);
        self.any.get_or_insert(index);
        if has_foreign {
            return QueryStatus::Continue;
        }
        self.specific = Some(index);
        QueryStatus::Stop
    }

    /// The index, among the fonts offered, of the one picked.
    fn chosen(&self) -> Option<usize> {
        self.specific.or(self.any)
    }
}

fn has_glyph(font: &QueryFont, c: char) -> bool {
    font.charmap()
        .and_then(|charmap| charmap.map(c))
        .is_some_and(|glyph| glyph != 0)
}

/// Whether epaint can load the font at `index` in `data`, checked with the
/// parsers it uses (harfrust for shaping, skrifa for outlines). egui panics
/// on a font installed up front that it cannot parse, where a font it
/// discovers is only skipped: check every font given to it up front.
pub fn parses(data: &FontBytes, index: u32) -> bool {
    harfrust::Font::new(harfrust::font::Blob::from(Arc::clone(data)), index).is_some()
        && skrifa::FontRef::from_index((**data).as_ref(), index).is_ok()
}

/// [`parses`], and the face draws the probes.
fn loads(face: &Face, probes: &[char]) -> bool {
    use skrifa::MetadataProvider as _;
    if !parses(&face.data, face.index) {
        return false;
    }
    let Ok(font) = skrifa::FontRef::from_index((*face.data).as_ref(), face.index) else {
        return false;
    };
    let (charmap, outlines) = (font.charmap(), font.outline_glyphs());
    probes.iter().all(|&c| {
        charmap
            .map(c)
            .is_some_and(|glyph| outlines.get(glyph).is_some())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_han_catalogues_ask_for_a_face() {
        let ja = han_locale("ja").unwrap();
        assert_eq!((ja.locale.language(), ja.region), ("ja", "JP"));
        let zh = han_locale("zh-CN").unwrap();
        assert_eq!(
            (zh.locale.language(), zh.locale.region(), zh.region),
            ("zh", Some("SG"), "SC")
        );
        assert!(zh.probes.contains(&'这'));
        for other in ["en", "fr", "de", "es", "it", "pt-BR", "auto", ""] {
            assert!(han_locale(other).is_none(), "{other}");
        }
        for id in HAN_CATALOGUES {
            assert!(han_locale(id).is_some(), "{id}");
        }
        assert!(HanFaces::spawn().get("fr").is_none());
    }

    #[test]
    fn another_regions_variant_is_moved_to_the_languages() {
        assert_eq!(
            regional_variant("Noto Sans CJK KR", "JP").as_deref(),
            Some("Noto Sans CJK JP")
        );
        assert_eq!(
            regional_variant("Noto Serif CJK JP", "SC").as_deref(),
            Some("Noto Serif CJK SC")
        );
        assert_eq!(
            regional_variant("Source Han Sans TC", "SC").as_deref(),
            Some("Source Han Sans SC")
        );
        // Already the language's, or not a regional family at all.
        assert_eq!(regional_variant("Noto Sans CJK JP", "JP"), None);
        for family in [
            "Droid Sans",
            "Yu Gothic",
            "Microsoft YaHei",
            "PingFang SC UI",
            "Sans",
        ] {
            assert_eq!(regional_variant(family, "JP"), None, "{family}");
        }
    }

    #[test]
    fn only_parseable_fonts_are_given_to_epaint() {
        let garbage: FontBytes = Arc::new(vec![0u8; 64]);
        assert!(!parses(&garbage, 0));
        let empty: FontBytes = Arc::new(Vec::<u8>::new());
        assert!(!parses(&empty, 0));
    }

    /// Offers `(family, has_probes, has_foreign)` in order, as fontique would,
    /// until the pick stops; returns the chosen index.
    fn pick(fonts: &[(u8, bool, bool)]) -> Option<usize> {
        let mut pick = Pick::default();
        for &(family, probes, foreign) in fonts {
            if pick.offer(family, probes, foreign) == QueryStatus::Stop {
                break;
            }
        }
        pick.chosen()
    }

    #[test]
    fn a_face_made_for_the_language_wins_within_the_systems_family() {
        // Droid Sans: DroidSansFallback first, DroidSansJapanese after it.
        assert_eq!(pick(&[(1, true, true), (1, true, false)]), Some(1));
        // A family without such a face keeps its first font with the probes.
        assert_eq!(pick(&[(1, false, false), (1, true, true)]), Some(1));
        // A lower-ranked family never wins, even with a specific face.
        assert_eq!(pick(&[(1, true, true), (2, true, false)]), Some(0));
        // A family with no font that has the probes is passed over.
        assert_eq!(pick(&[(1, false, false), (2, true, false)]), Some(1));
        assert_eq!(pick(&[(1, false, false), (2, false, true)]), None);
    }

    /// On whatever fonts the system has: each language's face can be loaded
    /// and has the language's probes, and where a family exists in both the
    /// Japanese and the Simplified Chinese variant (Noto Sans CJK, Source
    /// Han Sans), neither language is left on another region's. A bare CI
    /// runner finds no face and has nothing to check.
    #[test]
    fn each_language_gets_a_loadable_face_of_its_own_region() {
        let faces = HanFaces::spawn();
        for id in HAN_CATALOGUES {
            let han = han_locale(id).unwrap();
            let Some(face) = faces.get(id) else { continue };
            assert!(loads(&face, han.probes), "{}", face.name);
            let family = face.name.split(':').nth(1).unwrap();
            if let Some(variant) = regional_variant(family, han.region) {
                let mut collection = Collection::new(CollectionOptions {
                    shared: false,
                    system_fonts: true,
                });
                assert!(
                    collection.family_id(&variant).is_none(),
                    "{id} drawn with {family} although {variant} is installed"
                );
            }
        }
    }
}
