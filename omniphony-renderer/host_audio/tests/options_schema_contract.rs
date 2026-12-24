//! The options-schema contract with the Studio (`docs/live-options-registry.md`):
//! every live option the engine (`renderer::options`) or the standalone host
//! (`host_audio`) declares must be one the Studio can show.
//!
//! - The schema is well formed: key, kind, default, flags, and a grouped
//!   option's group key, mode and effect.
//! - Every `i18nKey` and `helpI18nKey`, the group's too, resolves in the
//!   Studio's `i18n/en.json`. The other locales are held to `en.json` by the
//!   Studio core's own tests.
//!
//! An option declared here and invisible there is the silent omission the
//! registry exists to prevent, so this is a hard gate. It lives in this crate
//! because it is the one that sees both schemas.

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

const KINDS: &[&str] = &[
    "bool",
    "enum",
    "string",
    "float",
    "int",
    "optional_int",
    "float_array",
    "dynamic_enum",
];
const GROUP_MODES: &[&str] = &["live", "staged"];
const GROUP_EFFECTS: &[&str] = &[
    "none",
    "replan",
    "topology",
    "evaluation",
    "reload",
    "restart_output",
    "restart_input",
];
/// Sets a `dynamic_enum` option draws its values from at run time.
const DYNAMIC_SOURCES: &[&str] = &["backends"];

/// Whether `key` names a text in the catalogue: flat, literally dotted keys,
/// nested objects tolerated.
fn resolves(catalogue: &Value, key: &str) -> bool {
    if catalogue.get(key).is_some_and(Value::is_string) {
        return true;
    }
    key.split('.')
        .try_fold(catalogue, |node, part| node.as_object()?.get(part))
        .is_some_and(Value::is_string)
}

/// A field for a message: a string bare, anything else as JSON.
fn shown(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn one_of(value: Option<&Value>, allowed: &[&str]) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|v| allowed.contains(&v))
}

/// A lower-case name: a letter, then letters, `_` and, if allowed, digits.
fn is_name(name: &str, digits: bool) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c == '_' || (digits && c.is_ascii_digit()))
}

/// Every breach of the contract in a dumped schema.
fn failures(schema: &str, english: &Value) -> Vec<String> {
    let specs = match serde_json::from_str::<Value>(schema) {
        Err(e) => return vec![format!("cannot parse the schema: {e}")],
        Ok(Value::Array(specs)) if !specs.is_empty() => specs,
        Ok(_) => return vec!["schema is not a non-empty array".to_owned()],
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for spec in &specs {
        let field = |name: &str| spec.get(name);
        let Some(key) = field("key")
            .and_then(Value::as_str)
            .filter(|key| is_name(key, true))
        else {
            let key = field("key").map_or("undefined".to_owned(), Value::to_string);
            out.push(format!("bad option key: {key}"));
            continue;
        };
        let mut fail = |message: String| out.push(format!("{key}: {message}"));
        if !seen.insert(key) {
            fail("duplicate key".to_owned());
        }
        let kind = field("kind");
        if !one_of(kind, KINDS) {
            fail(format!("unknown kind '{}'", shown(kind)));
        }
        let default = field("default");
        match kind.and_then(Value::as_str) {
            Some("enum") => match field("values").and_then(Value::as_array) {
                Some(values) if values.len() >= 2 => {
                    if !default.is_some_and(|d| values.contains(d)) {
                        fail(format!("default '{}' not in values", shown(default)));
                    }
                }
                _ => fail("enum without >= 2 values".to_owned()),
            },
            Some("dynamic_enum") => {
                let source = field("source");
                if !one_of(source, DYNAMIC_SOURCES) {
                    let source = shown(source);
                    fail(format!("dynamic_enum with unknown source '{source}'"));
                }
            }
            Some("float_array") => match field("len").and_then(Value::as_u64) {
                Some(len) if len >= 1 => {
                    let values = default.and_then(Value::as_array);
                    if values.is_none_or(|values| values.len() as u64 != len) {
                        fail(format!("default is not an array of {len} numbers"));
                    }
                }
                _ => fail("float_array without a length".to_owned()),
            },
            _ => {}
        }
        if let Some(group) = field("group") {
            match group
                .get("key")
                .and_then(Value::as_str)
                .filter(|name| is_name(name, false))
            {
                None => fail(format!("bad group {group}")),
                Some(name) => {
                    for (what, allowed) in [("mode", GROUP_MODES), ("effect", GROUP_EFFECTS)] {
                        let value = group.get(what);
                        if !one_of(value, allowed) {
                            let value = shown(value);
                            fail(format!("group {name} has unknown {what} '{value}'"));
                        }
                    }
                    let text = group.get("i18nKey");
                    if !text
                        .and_then(Value::as_str)
                        .is_some_and(|k| resolves(english, k))
                    {
                        let text = shown(text);
                        fail(format!(
                            "group i18nKey '{text}' does not resolve in en.json"
                        ));
                    }
                }
            }
        }
        // `null` is a declared default too: the value the renderer was built
        // with.
        if default.is_none() {
            fail("missing default".to_owned());
        }
        if !field("flags").is_some_and(Value::is_array) {
            fail("missing flags".to_owned());
        }
        for (name, required) in [("i18nKey", true), ("helpI18nKey", false)] {
            let text = field(name);
            if text.is_none() && !required {
                continue;
            }
            if !text
                .and_then(Value::as_str)
                .is_some_and(|k| resolves(english, k))
            {
                let text = shown(text);
                fail(format!("{name} '{text}' does not resolve in en.json"));
            }
        }
    }
    out
}

fn studio_english() -> Value {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../omniphony-studio-egui/i18n/en.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn assert_contract(schema: &str) {
    let failures = failures(schema, &studio_english());
    if failures.is_empty() {
        return;
    }
    if std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| !v.is_empty()) {
        println!();
        for failure in &failures {
            println!("::error::options-schema: {failure}");
        }
    }
    panic!(
        "options-schema contract: {} failure(s)\n  - {}",
        failures.len(),
        failures.join("\n  - ")
    );
}

#[test]
fn the_studio_can_show_every_engine_option() {
    assert_contract(&renderer::options::schema_json());
}

#[test]
fn the_studio_can_show_every_host_option() {
    assert_contract(&host_audio::host_options_schema_json());
}

/// A well-formed option of every special kind, and one breach at a time.
#[test]
fn each_breach_of_the_contract_is_reported() {
    let english = serde_json::json!({"a.label": "A", "nested": {"help": "H"}, "a.list": []});
    let valid = serde_json::json!([
        {"key": "mode_2", "kind": "enum", "values": ["x", "y"], "default": "x", "flags": [],
         "i18nKey": "a.label", "helpI18nKey": "nested.help",
         "group": {"key": "room", "mode": "live", "effect": "replan", "i18nKey": "a.label"}},
        {"key": "size", "kind": "float_array", "len": 2, "default": [1.0, 2.0], "flags": [],
         "i18nKey": "a.label"},
        {"key": "backend", "kind": "dynamic_enum", "source": "backends", "default": null,
         "flags": [], "i18nKey": "a.label"},
    ]);
    let check = |schema: &Value| failures(&schema.to_string(), &english);
    assert_eq!(check(&valid), Vec::<String>::new());

    // (option, path of the field, what it becomes — removed if None, message)
    let remove = None;
    let to = |value: Value| Some(value);
    let cases: Vec<(usize, &str, Option<Value>, &str)> = vec![
        (0, "/key", to("Mode".into()), r#"bad option key: "Mode""#),
        (0, "/key", to("2mode".into()), r#"bad option key: "2mode""#),
        (0, "/key", remove.clone(), "bad option key: undefined"),
        (1, "/key", to("mode_2".into()), "mode_2: duplicate key"),
        (
            1,
            "/kind",
            to("colour".into()),
            "size: unknown kind 'colour'",
        ),
        (
            0,
            "/values",
            to(serde_json::json!(["x"])),
            "mode_2: enum without >= 2 values",
        ),
        (
            0,
            "/default",
            to("z".into()),
            "mode_2: default 'z' not in values",
        ),
        (
            2,
            "/source",
            to("moods".into()),
            "backend: dynamic_enum with unknown source 'moods'",
        ),
        (
            1,
            "/len",
            remove.clone(),
            "size: float_array without a length",
        ),
        (
            1,
            "/len",
            to(0.into()),
            "size: float_array without a length",
        ),
        (
            1,
            "/len",
            to(3.into()),
            "size: default is not an array of 3 numbers",
        ),
        (0, "/group", to(Value::Null), "mode_2: bad group null"),
        (0, "/group/key", to("room2".into()), "mode_2: bad group "),
        (
            0,
            "/group/mode",
            to("soon".into()),
            "mode_2: group room has unknown mode 'soon'",
        ),
        (
            0,
            "/group/effect",
            remove.clone(),
            "mode_2: group room has unknown effect 'undefined'",
        ),
        (
            0,
            "/group/i18nKey",
            to("a.no".into()),
            "mode_2: group i18nKey 'a.no' does not resolve in en.json",
        ),
        (2, "/default", remove.clone(), "backend: missing default"),
        (0, "/flags", remove.clone(), "mode_2: missing flags"),
        (
            0,
            "/i18nKey",
            remove.clone(),
            "mode_2: i18nKey 'undefined' does not resolve in en.json",
        ),
        (
            0,
            "/i18nKey",
            to("a.list".into()),
            "mode_2: i18nKey 'a.list' does not resolve in en.json",
        ),
        (
            0,
            "/helpI18nKey",
            to("nested".into()),
            "mode_2: helpI18nKey 'nested' does not resolve in en.json",
        ),
    ];
    for (option, path, value, message) in cases {
        let mut schema = valid.clone();
        let (parent, field) = path.rsplit_once('/').unwrap();
        let parent = schema[option].pointer_mut(parent).unwrap();
        let parent = parent.as_object_mut().unwrap();
        match value {
            Some(value) => parent.insert(field.to_owned(), value),
            None => parent.remove(field),
        };
        let found = check(&schema);
        assert_eq!(found.len(), 1, "{path}: {found:?}");
        assert!(found[0].starts_with(message), "{path}: {found:?}");
    }

    for (schema, message) in [
        ("[]", "schema is not a non-empty array"),
        ("{}", "schema is not a non-empty array"),
        ("[", "cannot parse the schema: "),
    ] {
        let found = failures(schema, &english);
        assert_eq!(found.len(), 1);
        assert!(found[0].starts_with(message), "{found:?}");
    }
}
