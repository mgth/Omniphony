//! What a translator has left to do: every catalogue under `../i18n/` against
//! `en.json`, in three lists.
//!
//! - missing: a key of `en.json` the catalogue lacks;
//! - orphaned: a key of the catalogue `en.json` lacks;
//! - leftover: a translatable text left identical to English.
//!
//! A report, not a gate: missing and orphaned keys, and mismatched
//! placeholders, already fail `every_catalogue_matches_english_structure`
//! (`src/i18n.rs`), and a leftover is a guess, since some words are the same in
//! two languages. In GitHub Actions it also annotates the run. To read it, and
//! to fail on any finding:
//!
//! ```sh
//! cargo test -p omniphony-studio-core --locked --test i18n_report -- --nocapture
//! I18N_STRICT=1 cargo test -p omniphony-studio-core --locked --test i18n_report -- --nocapture
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value;

const REFERENCE: &str = "en";

/// Keys whose text is meant to be the same in every language, or is a loanword
/// in some. Extend it when a translation keeps the English text on purpose.
const LEFTOVER_ALLOW_KEYS: &[&str] = &[
    "app.title",
    "audio.summary",
    "status.audioFormat",
    "status.latencyFallback",
    // Feature and proper names and literal tokens, kept in every locale.
    "distance.title",
    "distance.infoTitle",
    "spread.mode.objectSize",
    "vbap.cart",
    "vbap.polar",
    "audio.rampModeFrame",
    // "Spread" is a loanword in the Latin-script locales, so "Spread min" and
    // "Spread max" are the same there.
    "backendParam.spread_min",
    "backendParam.spread_max",
    // A literal format token and a proper name (Spagnol's PRTF model).
    "audio.formatCaf",
    "binaural.hrtfSource.prtf",
    // Product names of the head trackers the engine reads.
    "binaural.trackSource.nx",
    "binaural.trackSource.sony",
    // "File", "Stream" and "named pipe" are loanwords in Italian.
    "audio.backendFile",
    "audio.namedPipe",
];
const LEFTOVER_ALLOW_PREFIXES: &[&str] = &["renderer.perf."];

/// A catalogue in the order of its file, which the report keeps.
struct Catalogue {
    keys: Vec<String>,
    texts: HashMap<String, Value>,
}

impl<'de> Deserialize<'de> for Catalogue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InOrder;
        impl<'de> Visitor<'de> for InOrder {
            type Value = Catalogue;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object of texts")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Catalogue, A::Error> {
                let mut catalogue = Catalogue {
                    keys: Vec::new(),
                    texts: HashMap::new(),
                };
                while let Some((key, text)) = map.next_entry::<String, Value>()? {
                    if catalogue.texts.insert(key.clone(), text).is_none() {
                        catalogue.keys.push(key);
                    }
                }
                Ok(catalogue)
            }
        }
        deserializer.deserialize_map(InOrder)
    }
}

/// Whether a text carries prose, so that an identical copy is worth reporting:
/// two words of three letters or more once `{placeholders}`, tags and
/// punctuation are out.
fn is_translatable(text: &Value) -> bool {
    let Some(text) = text.as_str() else {
        return false;
    };
    let prose = without(&without(text, '{', '}'), '<', '>');
    prose
        .split(|c: char| !c.is_alphabetic())
        .filter(|word| word.chars().count() >= 3)
        .count()
        >= 2
}

/// `text` with every `open…close` run replaced by a space. An `open` that is
/// never closed stays.
fn without(text: &str, open: char, close: char) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(open) {
        let Some((_, tail)) = after.split_once(close) else {
            break;
        };
        out.push_str(before);
        out.push(' ');
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn is_leftover_allowed(key: &str) -> bool {
    LEFTOVER_ALLOW_KEYS.contains(&key)
        || LEFTOVER_ALLOW_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

#[derive(Debug, Default, PartialEq)]
struct Findings<'a> {
    missing: Vec<&'a str>,
    orphaned: Vec<&'a str>,
    leftover: Vec<&'a str>,
}

impl Findings<'_> {
    fn count(&self) -> usize {
        self.missing.len() + self.orphaned.len() + self.leftover.len()
    }
}

fn compare<'a>(english: &'a Catalogue, locale: &'a Catalogue) -> Findings<'a> {
    let mut findings = Findings::default();
    let in_locale: HashSet<&str> = locale.keys.iter().map(String::as_str).collect();
    for key in &english.keys {
        if !in_locale.contains(key.as_str()) {
            findings.missing.push(key);
        }
    }
    for key in &locale.keys {
        match english.texts.get(key) {
            None => findings.orphaned.push(key),
            Some(text)
                if locale.texts[key] == *text
                    && is_translatable(text)
                    && !is_leftover_allowed(key) =>
            {
                findings.leftover.push(key);
            }
            Some(_) => {}
        }
    }
    findings
}

/// The first keys of a list, and whether there are more.
fn sample(keys: &[&str]) -> String {
    const SHOWN: usize = 15;
    let mut out = keys[..keys.len().min(SHOWN)].join(", ");
    if keys.len() > SHOWN {
        out.push_str(", …");
    }
    out
}

/// The report, the GitHub annotations that go with it, and how many findings
/// they hold.
fn report(english: &Catalogue, locales: &[(String, Catalogue)]) -> (String, Vec<String>, usize) {
    let mut text = format!(
        "i18n parity vs {REFERENCE}.json ({} keys)\n",
        english.keys.len()
    );
    let mut annotations = Vec::new();
    let mut total = 0;
    for (name, catalogue) in locales {
        let findings = compare(english, catalogue);
        let (missing, orphaned, leftover) = (
            findings.missing.len(),
            findings.orphaned.len(),
            findings.leftover.len(),
        );
        let _ = writeln!(
            text,
            "\n{name}: {missing} missing, {orphaned} orphaned, {leftover} leftover"
        );
        for (label, keys) in [
            ("missing: ", &findings.missing),
            ("orphaned:", &findings.orphaned),
            ("leftover:", &findings.leftover),
        ] {
            if !keys.is_empty() {
                let _ = writeln!(text, "  {label} {}", sample(keys));
            }
        }
        if findings.count() > 0 {
            annotations.push(format!(
                "::warning title=i18n {name}::{missing} missing, {orphaned} orphaned, {leftover} \
                 English leftovers. Missing/orphaned keys also fail the core's \
                 every_catalogue_matches_english_structure test; leftovers are advisory (run \
                 `cargo test -p omniphony-studio-core --test i18n_report -- --nocapture`)."
            ));
        }
        total += findings.count();
    }
    let _ = match total {
        0 => write!(text, "\nAll locales are in parity."),
        _ => write!(text, "\n{total} problem(s) across locales."),
    };
    (text, annotations, total)
}

#[test]
fn report_what_the_catalogues_leave_untranslated() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../i18n");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("the catalogues' directory")
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".json").map(str::to_owned)
        })
        .collect();
    names.sort();
    let load = |name: &str| -> Catalogue {
        let text = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name}.json: {e}"))
    };
    let english = load(REFERENCE);
    names.retain(|name| name != REFERENCE);
    assert!(!names.is_empty(), "no catalogue beside {REFERENCE}.json");
    let locales: Vec<_> = names.into_iter().map(|n| (n.clone(), load(&n))).collect();

    let (text, annotations, total) = report(&english, &locales);
    // GitHub only reads a command at the start of a line. The test harness
    // may have left one open, and the other tests report meanwhile: start on a
    // new line, and print it all at once.
    let mut out = String::from("\n");
    if std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| !v.is_empty()) {
        for annotation in annotations {
            out.push_str(&annotation);
            out.push('\n');
        }
    }
    println!("{out}{text}");
    let strict = std::env::var_os("I18N_STRICT").is_some_and(|v| !v.is_empty() && v != "0");
    assert!(!strict || total == 0, "{total} i18n problem(s), see above");
}

fn catalogue(json: &str) -> Catalogue {
    serde_json::from_str(json).unwrap()
}

#[test]
fn each_kind_of_problem_is_found_and_counted() {
    let english = catalogue(
        r#"{"z.gone":"Gone","a.same":"Reset the view","b.done":"Close the window",
            "app.title":"Omniphony Studio Title","renderer.perf.x":"Render time spent"}"#,
    );
    let french = catalogue(
        r#"{"a.same":"Reset the view","b.done":"Fermer la fenêtre","c.new":"Nouveau",
            "app.title":"Omniphony Studio Title","renderer.perf.x":"Render time spent"}"#,
    );
    let findings = compare(&english, &french);
    assert_eq!(findings.missing, ["z.gone"]);
    assert_eq!(findings.orphaned, ["c.new"]);
    assert_eq!(findings.leftover, ["a.same"]);

    let (text, annotations, total) = report(&english, &[("fr".to_owned(), french)]);
    assert_eq!(total, 3);
    assert_eq!(
        text,
        "i18n parity vs en.json (5 keys)\n\
         \nfr: 1 missing, 1 orphaned, 1 leftover\n  \
           missing:  z.gone\n  orphaned: c.new\n  leftover: a.same\n\
         \n3 problem(s) across locales."
    );
    assert_eq!(annotations.len(), 1);
    assert!(annotations[0].starts_with("::warning title=i18n fr::1 missing, 1 orphaned, 1 "));

    let (text, annotations, total) = report(&english, &[]);
    assert_eq!((annotations.len(), total), (0, 0));
    assert!(text.ends_with("\nAll locales are in parity."));
}

#[test]
fn only_prose_counts_as_translatable() {
    for prose in ["Reset the view", "a <b>bold</b> word here", "été déjà"] {
        assert!(is_translatable(&prose.into()), "{prose}");
    }
    for token in [
        "",
        "Cancel",
        "{rate} • {format}",
        "<b class=\"some words here\">OK</b>",
        "-3 dB / 48 Hz",
        "Name {some long words}",
    ] {
        assert!(!is_translatable(&token.into()), "{token}");
    }
    // An opening brace that never closes hides nothing after it.
    assert!(is_translatable(&"{ some words".into()));
    assert!(!is_translatable(&Value::Null));
}

#[test]
fn a_long_list_is_cut_after_fifteen_keys() {
    let keys: Vec<&str> = vec!["k"; 16];
    assert_eq!(sample(&keys[..15]), vec!["k"; 15].join(", "));
    assert_eq!(sample(&keys), format!("{}, …", vec!["k"; 15].join(", ")));
}
