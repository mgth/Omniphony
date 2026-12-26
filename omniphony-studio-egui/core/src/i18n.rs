//! Studio strings. The catalogues are `omniphony-studio-egui/i18n/*.json`,
//! embedded at build time.
//!
//! Every locale overrides English with its own entries: a missing translation
//! reads in English rather than as a raw key. Tests check the raw catalogues
//! for key and placeholder parity before this fallback can hide a gap.
//! `t` resolves a key and `tf` substitutes `{name}` placeholders.

use mgth_i18n::{Catalogs, fill};
use std::collections::HashSet;
use std::fmt::Display;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

/// The locales, in the order the language picker offers them. The first is the
/// base every other one falls back to.
const CATALOGUES: &[(&str, &str)] = &[
    ("en", include_str!("../../i18n/en.json")),
    ("fr", include_str!("../../i18n/fr.json")),
    ("de", include_str!("../../i18n/de.json")),
    ("ja", include_str!("../../i18n/ja.json")),
    ("es", include_str!("../../i18n/es.json")),
    ("it", include_str!("../../i18n/it.json")),
    ("pt-BR", include_str!("../../i18n/pt-BR.json")),
    ("zh-CN", include_str!("../../i18n/zh-CN.json")),
];

/// Index of the selected catalogue, shared by lookups and font selection.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

static TEXT: LazyLock<Catalogs> = LazyLock::new(|| load_catalogues(CATALOGUES));

fn load_catalogues(sources: &[(&str, &str)]) -> Catalogs {
    Catalogs::from_json("en", sources).unwrap_or_else(|_| {
        // Keep the other languages usable if an embedded file is malformed.
        // The structure test below checks the original files without recovery.
        let mut repaired = sources.to_vec();
        for (name, json) in &mut repaired {
            if let Err(error) = Catalogs::from_json(name, &[(*name, *json)]) {
                log::error!("[i18n] {name}.json: {error}");
                *json = "{}";
            }
        }
        Catalogs::from_json("en", &repaired).expect("invalid Studio locale list")
    })
}

/// The languages the picker offers, `auto` first. The label is the language's
/// own name: a reader looking for their language recognises it written the way
/// they write it, not the way English writes it.
pub const LOCALE_OPTIONS: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("en", "English"),
    ("fr", "Français"),
    ("de", "Deutsch"),
    ("ja", "日本語"),
    ("es", "Español"),
    ("it", "Italiano"),
    ("pt-BR", "Português (Brasil)"),
    ("zh-CN", "简体中文"),
];

/// Apply a preference: a locale name, or `auto` to follow the environment.
/// Anything unknown falls back to English, as `normalizeLocale` does.
pub fn set_locale(preference: &str) {
    let name = if preference == "auto" {
        detect_system_locale()
    } else {
        preference.to_owned()
    };
    let index = CATALOGUES
        .iter()
        .position(|(id, _)| *id == name)
        .unwrap_or(0);
    ACTIVE.store(index, Ordering::Relaxed);
}

/// The locale currently in force.
pub fn active_locale() -> &'static str {
    CATALOGUES[ACTIVE.load(Ordering::Relaxed).min(CATALOGUES.len() - 1)].0
}

/// The environment's language, mapped onto a catalogue.
///
/// The POSIX variables come first, most specific first, so a shell can still
/// force a language. Windows and a macOS app started from the Finder set none
/// of them, so the system's preferred UI languages follow, in the user's order
/// — what the web read from `navigator.languages`.
fn detect_system_locale() -> String {
    let variables = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok());
    locale_from(variables.chain(sys_locale::get_locales()))
}

/// [`detect_system_locale`] over any list of tags, so its rules are tested
/// without touching the process environment. Region matters for exactly two
/// of the catalogues — Brazilian Portuguese and simplified Chinese — so those
/// are matched on the full tag and everything else on the language alone.
fn locale_from(candidates: impl IntoIterator<Item = String>) -> String {
    for value in candidates {
        let tag = value
            .split(['.', '@'])
            .next()
            .unwrap_or_default()
            .replace('_', "-")
            .to_ascii_lowercase();
        if tag.is_empty() || tag == "c" || tag == "posix" {
            continue;
        }
        if tag.starts_with("pt-br") {
            return "pt-BR".to_owned();
        }
        if tag.starts_with("zh-cn") || tag.starts_with("zh-hans") {
            return "zh-CN".to_owned();
        }
        for name in ["fr", "de", "ja", "es", "it", "en"] {
            if tag.starts_with(name) {
                return name.to_owned();
            }
        }
    }
    "en".to_owned()
}

/// The string for `key`, or the key itself when it is missing (like the web).
pub fn t(key: &str) -> &'static str {
    lookup(key).unwrap_or_else(|| {
        log::debug!("[i18n] missing key {key}");
        leak_key(key)
    })
}

/// `t(key)` when the key exists, for callers that probe for an optional
/// string (a translated parameter help, say) and fall back to their own.
pub fn lookup(key: &str) -> Option<&'static str> {
    // `get` borrows from the catalogues, not from `key`, and tells a missing
    // key from a translation equal to the key itself.
    TEXT.get(CATALOGUES[ACTIVE.load(Ordering::Relaxed)].0, key)
}

fn leak_key(key: &str) -> &'static str {
    // Missing keys are a development-time defect; a small leak per distinct
    // key keeps the signature borrow-free. Per distinct key, not per call: a
    // missing key asked for on every frame would otherwise grow the heap for
    // as long as the window repaints.
    static LEAKED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut leaked = LEAKED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(interned) = leaked.get(key) {
        return interned;
    }
    let interned: &'static str = Box::leak(key.to_owned().into_boxed_str());
    leaked.insert(interned);
    interned
}

/// Replace `{name}` placeholders once. Values are literal, and the last
/// argument wins when a name is repeated.
pub fn tf(key: &str, values: &[(&str, &str)]) -> String {
    let args: Vec<_> = values
        .iter()
        .map(|(name, value)| (*name, value as &dyn Display))
        .collect();
    fill(t(key), &args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_key_is_leaked_once_not_once_per_call() {
        let first = t("no.such.key.anywhere");
        let second = t("no.such.key.anywhere");
        assert_eq!(first, "no.such.key.anywhere");
        assert!(std::ptr::eq(first, second));
        assert_eq!(lookup("no.such.key.anywhere"), None);
    }

    /// `lookup` relies on `Catalogs::get` to tell these two cases apart: its
    /// callers show their own text when a key is missing.
    #[test]
    fn a_translation_equal_to_its_key_is_not_a_missing_key() {
        let text = Catalogs::from_json("en", &[("en", r#"{"same":"same"}"#), ("fr", "{}")])
            .expect("valid catalogues");
        for locale in ["en", "fr"] {
            assert_eq!(text.get(locale, "same"), Some("same"));
            assert_eq!(text.get(locale, "absent"), None);
        }
    }

    #[test]
    fn catalogue_loads_and_substitutes() {
        assert_eq!(t("app.title"), "Omniphony Studio");
        assert_eq!(
            tf("updates.available", &[("version", "1.2.3")]),
            "Update available: 1.2.3"
        );
        assert_eq!(t("no.such.key"), "no.such.key");
    }

    #[test]
    fn repeated_arguments_use_the_last_value_and_missing_arguments_stay_visible() {
        assert_eq!(
            tf("audio.summary", &[("rate", "44.1"), ("rate", "48")]),
            "{device} • 48 • {format}"
        );
    }

    #[test]
    fn every_catalogue_matches_english_structure() {
        Catalogs::from_json("en", CATALOGUES)
            .unwrap()
            .validate()
            .unwrap();
    }

    #[test]
    fn incomplete_or_malformed_files_do_not_disable_other_languages() {
        let text = load_catalogues(&[
            ("en", r#"{"title":"Title","cancel":"Cancel"}"#),
            ("de", r#"{"title":"Titel"}"#),
            ("fr", "{"),
        ]);
        assert_eq!(text.tr("de", "title"), "Titel");
        assert_eq!(text.tr("de", "cancel"), "Cancel");
        assert_eq!(text.tr("fr", "title"), "Title");
    }

    #[test]
    fn each_catalogue_actually_translates() {
        assert_eq!(TEXT.tr("en", "common.cancel"), "Cancel");
        for (name, _) in &CATALOGUES[1..] {
            assert_ne!(
                TEXT.tr(name, "common.cancel"),
                "Cancel",
                "{name} left a common key untranslated"
            );
        }
    }

    #[test]
    fn the_two_region_sensitive_tags_are_matched_on_the_full_tag() {
        let one = |value: &str| locale_from([value.to_owned()]);
        // Region matters for exactly these two catalogues.
        assert_eq!(one("pt_BR.UTF-8"), "pt-BR");
        assert_eq!(one("zh_CN.UTF-8"), "zh-CN");
        for unsupported in ["pt", "pt-PT", "zh", "zh-Hant-TW", "zh-TW"] {
            assert_eq!(one(unsupported), "en");
            assert_eq!(locale_from([unsupported.into(), "fr-CA".into()]), "fr");
        }
        // Everything else matches on the language alone.
        assert_eq!(one("fr_CA.UTF-8"), "fr");
        // The C locale says nothing about a language.
        assert_eq!(one("C"), "en");
    }

    #[test]
    fn a_silent_candidate_defers_to_the_next_one() {
        let tags = |list: &[&str]| locale_from(list.iter().map(|s| s.to_string()));
        assert_eq!(tags(&["C", "de_DE.UTF-8"]), "de");
        assert_eq!(tags(&[]), "en");
    }

    #[test]
    fn system_language_tags_map_like_the_posix_variables() {
        // What Windows and macOS report: BCP 47 tags, scripts included.
        let one = |value: &str| locale_from([value.to_owned()]);
        assert_eq!(one("fr-FR"), "fr");
        assert_eq!(one("pt-BR"), "pt-BR");
        assert_eq!(one("zh-Hans-CN"), "zh-CN");
        assert_eq!(one("ja"), "ja");
    }

    #[test]
    fn an_unknown_system_language_lets_a_later_preference_through() {
        // A user whose first language has no catalogue gets their second
        // choice, not English.
        let tags = |list: &[&str]| locale_from(list.iter().map(|s| s.to_string()));
        assert_eq!(tags(&["ru-RU", "de-DE", "en-US"]), "de");
    }
}
