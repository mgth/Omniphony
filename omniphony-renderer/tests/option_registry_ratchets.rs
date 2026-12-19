//! Ratchets for the option registry workstream (mgth/Omniphony#1068, step B0).
//!
//! The registry (`renderer::options`, `docs/live-options-registry.md`) is
//! meant to be the one declaration of every live option. Two things still
//! stand in its way, and this file counts both, so that the progress is
//! measured and cannot be undone:
//!
//! - **`hand-wired-row`**: registry rows written by hand (an `OptionSpec`
//!   literal in `renderer/src`, a `HostOptionSpec` one in
//!   `host_audio/src`) rather than declared through `declared_options!`.
//!   Each costs some thirty lines that repeat its bounds and default.
//! - **`dedicated-address`**: the addresses of their own (an alias the
//!   registry row lists, or one of [`OTHER_DEDICATED`]) through which the
//!   Studio's core (`omniphony-studio-egui/core/src/`) still sets a
//!   registry option, rather than the generic `/omniphony/control/option`.
//!   Distinct addresses per file, not functions: one function sending every
//!   alias would be no progress.
//!
//! The counts are kept per file in `tests/option-registry-baseline.txt`, as
//! the Studio's architecture ratchet keeps its own:
//!
//! - a count above its baseline fails: declare the option, or send it
//!   through the generic path, rather than raising the count;
//! - a count below its baseline fails too, so that the progress is recorded:
//!   run `UPDATE_OPTION_REGISTRY_BASELINE=1 cargo test --test
//!   option_registry_ratchets` and commit the lowered file with the change
//!   that earned it.
//!
//! `UPDATE_OPTION_REGISTRY_BASELINE=allow-increase` rewrites the file even
//! when a count grew. It is the maintainer's escape hatch, never a way to get
//! a change through.
//!
//! A third test holds the Studio's sliders to the published schema: a widget
//! that writes a numeric registry option and spells its range as literals
//! must spell the schema's range ([`studio_widget_ranges_follow_the_schema`]).
//! The ranges that already differ are listed in [`KNOWN_DRIFT`], a list that
//! can only shrink: which side is right is a behaviour decision, not this
//! test's.
//!
//! The scans are lexical, not a parse: comments and test-only items
//! (`#[cfg(test)]`, `#[cfg(all(test, …))]`, and the files of out-of-line
//! test modules) are skipped. They are tripwires, cross-checked against the registry itself so
//! that a scan that stops seeing what it counts fails instead of passing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use renderer::options::{LIVE_OPTIONS, LegacyAddr};

const BASELINE: &str = "tests/option-registry-baseline.txt";
const UPDATE_VAR: &str = "UPDATE_OPTION_REGISTRY_BASELINE";

const HAND_WIRED_ROW: &str = "hand-wired-row";
const DEDICATED_ADDRESS: &str = "dedicated-address";

/// Addresses that set a registry option without being its alias: the
/// option's row cannot list them, because they take another shape. Each is
/// named by its `osc_contract` constant.
const OTHER_DEDICATED: &[(&str, &str)] = &[
    // The realtime path: the gain and a sequence number, so that the engine
    // drops a stale update from a slider drag.
    ("CONTROL_REALTIME_MASTER_GAIN", "master_gain"),
    // One ear of the pair the option holds: `[ear, gain]`.
    ("CONTROL_BINAURAL_EAR_GAIN", "binaural_ear_gains"),
];

// ── Lexical scan ────────────────────────────────────────────────────────

/// A source file with its comments and its `#[cfg(test)]` items blanked.
/// Blanked bytes become spaces and newlines survive, so positions agree
/// between the two views.
struct Scanned {
    /// String and character literals blanked too, their quotes kept.
    code: String,
    /// String literals kept as written.
    text: String,
    /// The out-of-line modules it declares under a test-only `cfg`.
    test_modules: Vec<String>,
}

fn is_ident(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphanumeric()
}

fn blank_byte(c: u8) -> u8 {
    if c == b'\n' { b'\n' } else { b' ' }
}

/// Length of the UTF-8 character that starts with `lead`.
fn utf8_len(lead: u8) -> usize {
    match lead {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

fn scan(src: &str) -> Scanned {
    let b = src.as_bytes();
    let mut code = Vec::with_capacity(b.len());
    let mut text = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        // Line comment, doc comments included.
        if c == b'/' && next == Some(b'/') {
            let end = b[i..]
                .iter()
                .position(|&x| x == b'\n')
                .map_or(b.len(), |p| i + p);
            for &x in &b[i..end] {
                code.push(blank_byte(x));
                text.push(blank_byte(x));
            }
            i = end;
            continue;
        }
        // Block comment, nested as Rust allows.
        if c == b'/' && next == Some(b'*') {
            let mut depth = 0usize;
            let mut k = i;
            while k < b.len() {
                if b[k] == b'/' && b.get(k + 1) == Some(&b'*') {
                    depth += 1;
                    k += 2;
                } else if b[k] == b'*' && b.get(k + 1) == Some(&b'/') {
                    depth -= 1;
                    k += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    k += 1;
                }
            }
            let end = k.min(b.len());
            for &x in &b[i..end] {
                code.push(blank_byte(x));
                text.push(blank_byte(x));
            }
            i = end;
            continue;
        }
        let starts_token = i == 0 || !is_ident(b[i - 1]);
        // Raw string: r"…", r#"…"#, br"…".
        if starts_token && (c == b'r' || (c == b'b' && next == Some(b'r'))) {
            let open = if c == b'b' { i + 2 } else { i + 1 };
            let quote = open + b[open..].iter().take_while(|&&x| x == b'#').count();
            if b.get(quote) == Some(&b'"') {
                let hashes = quote - open;
                let body = quote + 1;
                let mut k = body;
                while k < b.len()
                    && !(b[k] == b'"'
                        && b.len() >= k + 1 + hashes
                        && b[k + 1..k + 1 + hashes].iter().all(|&x| x == b'#'))
                {
                    k += 1;
                }
                let end = k.min(b.len());
                code.extend_from_slice(&b[i..body]);
                text.extend_from_slice(&b[i..body]);
                for &x in &b[body..end] {
                    code.push(blank_byte(x));
                }
                text.extend_from_slice(&b[body..end]);
                let close = (end + 1 + hashes).min(b.len());
                code.extend_from_slice(&b[end..close]);
                text.extend_from_slice(&b[end..close]);
                i = close;
                continue;
            }
        }
        // String literal (a `b` prefix has already gone out as code).
        if c == b'"' {
            let body = i + 1;
            let mut k = body;
            while k < b.len() && b[k] != b'"' {
                k += if b[k] == b'\\' { 2 } else { 1 };
            }
            let end = k.min(b.len());
            code.push(b'"');
            text.push(b'"');
            for &x in &b[body..end] {
                code.push(blank_byte(x));
            }
            text.extend_from_slice(&b[body..end]);
            if end < b.len() {
                code.push(b'"');
                text.push(b'"');
            }
            i = end + 1;
            continue;
        }
        // Character literal, so that '"' does not open a string. A quote that
        // closes nothing is a lifetime or a label, and stays as code.
        if c == b'\'' {
            let close = match next {
                Some(b'\\') => b[i + 2..]
                    .iter()
                    .skip(1)
                    .position(|&x| x == b'\'' || x == b'\n')
                    .map(|p| i + 3 + p)
                    .filter(|&k| b[k] == b'\''),
                Some(lead) => {
                    let k = i + 1 + utf8_len(lead);
                    (b.get(k) == Some(&b'\'')).then_some(k)
                }
                None => None,
            };
            if let Some(k) = close {
                for &x in &b[i..=k] {
                    code.push(blank_byte(x));
                    text.push(blank_byte(x));
                }
                i = k + 1;
                continue;
            }
        }
        code.push(c);
        text.push(c);
        i += 1;
    }
    let mut scanned = Scanned {
        code: String::from_utf8(code).expect("only whole characters and spaces are copied"),
        text: String::from_utf8(text).expect("only whole characters and spaces are copied"),
        test_modules: Vec::new(),
    };
    scanned.test_modules = blank_test_items(&mut scanned);
    scanned
}

/// The index of the brace that closes the one at `open`, in `code`.
fn closing_brace(code: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (k, &c) in code.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return k;
                }
            }
            _ => {}
        }
    }
    code.len() - 1
}

/// Where the item that starts at `from` opens its body or ends: the first
/// `{` or `;` outside parentheses and brackets, so that a signature's
/// `[f32; 3]` neither ends it nor opens it.
fn item_end(code: &[u8], from: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, &c) in code.iter().enumerate().skip(from) {
        match c {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' | b';' if depth == 0 => return Some(k),
            _ => {}
        }
    }
    None
}

/// The `;` that ends the statement or item running from `from`: the first
/// one outside parentheses, brackets and braces.
fn statement_end(code: &[u8], from: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, &c) in code.iter().enumerate().skip(from) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => return Some(k),
            _ => {}
        }
    }
    None
}

/// The attributes that keep an item out of every build but the tests'.
/// `cfg(any(test, …))` is not one: the item builds outside the tests too.
const TEST_ONLY: [&str; 2] = ["#[cfg(test)]", "#[cfg(all(test,"];

/// Blank every item under a test-only `cfg`, and return the out-of-line
/// test modules it declares (`mod tests;`), whose files are skipped too.
fn blank_test_items(scanned: &mut Scanned) -> Vec<String> {
    let mut modules = Vec::new();
    for attr in TEST_ONLY {
        let mut from = 0;
        while let Some(at) = scanned.code[from..].find(attr).map(|p| from + p) {
            let code = scanned.code.as_bytes();
            // Past the attribute's closing bracket.
            let after = at
                + code[at..]
                    .iter()
                    .position(|&c| c == b']')
                    .expect("an attribute ends")
                + 1;
            let end = match item_end(code, after) {
                Some(k) if code[k] == b'{' => closing_brace(code, k) + 1,
                Some(k) => {
                    let item = scanned.code[after..k].trim();
                    if let Some(name) = item
                        .strip_prefix("pub(crate) mod ")
                        .or_else(|| item.strip_prefix("pub mod "))
                        .or_else(|| item.strip_prefix("mod "))
                    {
                        modules.push(name.trim().to_owned());
                    }
                    k + 1
                }
                None => code.len(),
            };
            let blanked: String = scanned.code[at..end]
                .bytes()
                .map(|c| blank_byte(c) as char)
                .collect();
            scanned.code.replace_range(at..end, &blanked);
            scanned.text.replace_range(at..end, &blanked);
            from = end;
        }
    }
    modules
}

/// The identifier that starts at `at`, if any.
fn ident_at(s: &str, at: usize) -> &str {
    let len = s.as_bytes()[at..]
        .iter()
        .take_while(|&&c| is_ident(c))
        .count();
    &s[at..at + len]
}

/// The start of every whole-word occurrence of `word` in `s`.
fn word_positions<'a>(s: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    s.match_indices(word).map(|(at, _)| at).filter(move |&at| {
        let b = s.as_bytes();
        (at == 0 || !is_ident(b[at - 1])) && b.get(at + word.len()).is_none_or(|&c| !is_ident(c))
    })
}

/// Every string literal in `range` of a scanned file, with its position.
fn string_literals(scanned: &Scanned, range: std::ops::Range<usize>) -> Vec<(usize, &str)> {
    let quotes: Vec<usize> = scanned.code.as_bytes()[range.clone()]
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c == b'"')
        .map(|(k, _)| range.start + k)
        .collect();
    quotes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[open, close]| (open, &scanned.text[open + 1..close]))
        .collect()
}

/// A function: its name and the span of its body, braces included.
struct Function {
    name: String,
    body: std::ops::Range<usize>,
    /// Inside an `impl` block.
    method: bool,
}

/// The functions of a scanned file, outermost only: a function nested in
/// another's body counts as part of it.
fn functions(scanned: &Scanned) -> Vec<Function> {
    let code = scanned.code.as_bytes();
    let impls: Vec<std::ops::Range<usize>> = word_positions(&scanned.code, "impl")
        .filter_map(|at| {
            let open = item_end(code, at)?;
            (code[open] == b'{').then(|| open..closing_brace(code, open))
        })
        .collect();
    let mut out = Vec::new();
    let mut taken_until = 0;
    for at in word_positions(&scanned.code, "fn") {
        if at < taken_until {
            continue;
        }
        let name_at = at
            + 2
            + code[at + 2..]
                .iter()
                .take_while(|c| c.is_ascii_whitespace())
                .count();
        let name = ident_at(&scanned.code, name_at);
        if name.is_empty() {
            // `fn(` is a function pointer type.
            continue;
        }
        let Some(open) = item_end(code, name_at) else {
            continue;
        };
        if code[open] == b';' {
            continue;
        }
        let close = closing_brace(code, open);
        out.push(Function {
            name: name.to_owned(),
            body: open..close + 1,
            method: impls.iter().any(|block| block.contains(&at)),
        });
        taken_until = close + 1;
    }
    out
}

/// A numeric literal (`2`, `-0.5`, `1e-6`, `10_000.0`) or a numeric
/// type's `MAX` or `MIN`, as a number.
fn parse_number(s: &str) -> Option<f64> {
    let s = s.trim();
    let bound = match s {
        "u8::MAX" => Some(f64::from(u8::MAX)),
        "u16::MAX" => Some(f64::from(u16::MAX)),
        "u32::MAX" => Some(f64::from(u32::MAX)),
        "i32::MAX" => Some(f64::from(i32::MAX)),
        "i32::MIN" => Some(f64::from(i32::MIN)),
        "u64::MAX" => Some(u64::MAX as f64),
        "i64::MAX" => Some(i64::MAX as f64),
        "i64::MIN" => Some(i64::MIN as f64),
        "f32::MAX" => Some(f64::from(f32::MAX)),
        "f32::MIN" => Some(f64::from(f32::MIN)),
        "f64::MAX" => Some(f64::MAX),
        "f64::MIN" => Some(f64::MIN),
        _ => None,
    };
    if bound.is_some() {
        return bound;
    }
    let cleaned: String = s.chars().filter(|&c| c != '_').collect();
    let cleaned = cleaned
        .trim_end_matches("f32")
        .trim_end_matches("f64")
        .trim_end_matches("i32")
        .trim_end_matches("i64")
        .trim_end_matches("u32");
    if cleaned.is_empty() || !cleaned.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
        return None;
    }
    cleaned.parse().ok()
}

/// The last inclusive range (`a..=b`) that starts after `after` and before
/// `before`: each bound as written, and as a number when it is a literal.
/// The last one only: a range further up belongs to another widget, and
/// is never read in place of a bound that is not a literal.
fn last_range(code: &str, after: usize, before: usize) -> Option<[(String, Option<f64>); 2]> {
    let token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':');
    let (k, _) = code[after..before].rmatch_indices("..=").next()?;
    let op = after + k;
    let left = code[..op].trim_end();
    let lo_start = left
        .char_indices()
        .rev()
        .take_while(|&(_, c)| token_char(c))
        .last()
        .map_or(left.len(), |(i, _)| i);
    let right = &code[op + 3..];
    let skip = right.len() - right.trim_start().len();
    let hi_len = right[skip..]
        .char_indices()
        .take_while(|&(i, c)| token_char(c) && !(c == '.' && right[skip + i..].starts_with("..")))
        .count();
    let lo = left[lo_start..].to_owned();
    let hi = right[skip..skip + hi_len].to_owned();
    let (lo_value, hi_value) = (parse_number(&lo), parse_number(&hi));
    Some([(lo, lo_value), (hi, hi_value)])
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

/// The repository root (this package lives in `omniphony-renderer/`).
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the renderer workspace sits in the repository")
        .to_path_buf()
}

/// Every Rust file under `dir` (repository-relative), scanned, keyed by its
/// repository-relative path. The files of out-of-line test modules are left
/// out, as their inline peers are blanked.
fn scanned_files(dir: &str) -> BTreeMap<String, Scanned> {
    let root = repo_root();
    let mut files = Vec::new();
    rust_files(&root.join(dir), &mut files);
    let mut scanned: BTreeMap<String, Scanned> = files
        .into_iter()
        .map(|path| {
            let rel = path
                .strip_prefix(&root)
                .expect("under the repository")
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
            (rel, scan(&text))
        })
        .collect();
    // `a/b.rs` declares its modules in `a/b/`; `mod.rs`, `lib.rs` and
    // `main.rs` in their own directory.
    let mut skipped: Vec<String> = Vec::new();
    for (rel, file) in &scanned {
        let (dir, stem) = rel.rsplit_once('/').unwrap_or(("", rel));
        let stem = stem.trim_end_matches(".rs");
        let base = if matches!(stem, "mod" | "lib" | "main") {
            dir.to_owned()
        } else {
            format!("{dir}/{stem}")
        };
        for module in &file.test_modules {
            skipped.push(format!("{base}/{module}.rs"));
            skipped.push(format!("{base}/{module}/"));
        }
    }
    scanned.retain(|rel, _| {
        !skipped
            .iter()
            .any(|skip| rel == skip || (skip.ends_with('/') && rel.starts_with(skip.as_str())))
    });
    scanned
}

// ── The registry, as the wire knows it ──────────────────────────────────

/// The `osc_contract` constants, by name, read from its source: the Studio
/// names an address by its constant, and only the source maps a name to
/// its value.
fn contract_constants() -> BTreeMap<String, String> {
    let path = repo_root().join("osc-contract/src/lib.rs");
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let scanned = scan(&source);
    let mut out = BTreeMap::new();
    for at in word_positions(&scanned.code, "const") {
        let rest = &scanned.code[at + "const".len()..];
        let name_at = at + "const".len() + (rest.len() - rest.trim_start().len());
        let name = ident_at(&scanned.code, name_at);
        let start = name_at + name.len();
        let Some(eq) = scanned.code[start..].find('=').map(|k| start + k) else {
            continue;
        };
        // `&str` alone: `[&str; N]` and other shapes hold no one address.
        if scanned.code[start..eq]
            .trim()
            .trim_start_matches(':')
            .trim()
            != "&str"
        {
            continue;
        }
        let Some(semi) = statement_end(scanned.code.as_bytes(), eq) else {
            continue;
        };
        let literals = string_literals(&scanned, eq..semi);
        if let [(_, value)] = literals[..] {
            out.insert(name.to_owned(), value.to_owned());
        }
    }
    assert!(
        out.len() > 100,
        "read only {} &str constants from osc-contract/src/lib.rs: the scan broke",
        out.len()
    );
    out
}

/// Every registry row's key and alias address: the core rows and the
/// standalone host's.
fn registry_aliases() -> Vec<(&'static str, LegacyAddr)> {
    LIVE_OPTIONS
        .iter()
        .map(|spec| (spec.key, spec.legacy_control_addr))
        .chain(
            host_audio::options::HOST_OPTIONS
                .iter()
                .map(|spec| (spec.key, spec.legacy_control_addr)),
        )
        .collect()
}

/// The published schema, core and host entries, keyed by option key.
fn published_schema() -> BTreeMap<String, serde_json::Value> {
    renderer::options::schema_entries()
        .into_iter()
        .chain(renderer::options::host_schema_entries(
            host_audio::options::HOST_OPTIONS,
        ))
        .map(|entry| {
            let key = entry["key"].as_str().expect("a schema key").to_owned();
            (key, entry)
        })
        .collect()
}

/// Every dedicated address that sets a registry option, mapped to the key it
/// sets: each row's alias and [`OTHER_DEDICATED`]. Checked against the
/// contract's constants, so a scan that misreads them fails here.
fn dedicated_addresses(constants: &BTreeMap<String, String>) -> BTreeMap<String, &'static str> {
    let values: BTreeSet<&str> = constants.values().map(String::as_str).collect();
    let mut out = BTreeMap::new();
    for (key, alias) in registry_aliases() {
        let addr = match alias {
            LegacyAddr::Exact(addr) => {
                assert!(
                    values.contains(addr),
                    "{key}: alias {addr} is no constant read from osc-contract"
                );
                addr.to_owned()
            }
            LegacyAddr::Prefixed { prefix, tail } => {
                assert!(
                    values.contains(prefix),
                    "{key}: alias prefix {prefix} is no constant read from osc-contract"
                );
                format!("{prefix}{tail}")
            }
            LegacyAddr::None => continue,
        };
        out.insert(addr, key);
    }
    let keys: BTreeSet<&str> = registry_aliases().iter().map(|(key, _)| *key).collect();
    for (name, key) in OTHER_DEDICATED {
        let addr = constants
            .get(*name)
            .unwrap_or_else(|| panic!("OTHER_DEDICATED names {name}, which osc-contract lacks"));
        assert!(
            keys.contains(key),
            "OTHER_DEDICATED names {key}, no registry key"
        );
        out.insert(addr.clone(), *key);
    }
    out
}

/// The addresses a span of code names: each contract constant it names
/// (`osc_contract::NAME`, an imported `NAME`, a local constant set to one),
/// each string literal spelling one, and each
/// `format!("{}tail", osc_contract::PREFIX)` it builds.
fn addresses_in(
    scanned: &Scanned,
    body: &std::ops::Range<usize>,
    constants: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let code = &scanned.code[body.clone()];
    let mut out = BTreeSet::new();
    for (k, c) in code.char_indices() {
        if !(c.is_ascii_uppercase() && (k == 0 || !is_ident(code.as_bytes()[k - 1]))) {
            continue;
        }
        if let Some(value) = constants.get(ident_at(code, k)) {
            out.insert(value.clone());
        }
    }
    let values: BTreeSet<&str> = constants.values().map(String::as_str).collect();
    for (_, literal) in string_literals(scanned, body.clone()) {
        if values.contains(literal) {
            out.insert(literal.to_owned());
        }
    }
    for (k, _) in code.match_indices("format!(") {
        let open = body.start + k + "format!(".len();
        let Some((quote, tail)) = string_literals(scanned, open..body.end).into_iter().next()
        else {
            continue;
        };
        if !scanned.code[open..quote].trim().is_empty() {
            continue;
        }
        let Some(tail) = tail.strip_prefix("{}") else {
            continue;
        };
        let after = &scanned.code[quote + tail.len() + 4..body.end];
        let after = after.trim_start();
        let Some(path) = after
            .strip_prefix(',')
            .map(str::trim_start)
            .and_then(|a| a.strip_prefix("osc_contract::"))
        else {
            continue;
        };
        let name = ident_at(path, 0);
        if path[name.len()..].trim_start().starts_with(')')
            && let Some(prefix) = constants.get(name)
        {
            out.insert(format!("{prefix}{tail}"));
        }
    }
    out
}

// ── Measures ────────────────────────────────────────────────────────────

type Counts = BTreeMap<(String, String), usize>;

/// Hand-written registry rows per file, and the keys they declare: the
/// core's `OptionSpec` literals in `renderer/src`, and the standalone
/// host's `HostOptionSpec` literals in `host_audio/src`. A row built by a
/// local macro counts once per invocation; the rows `declared_options!`
/// generates are written once, in the macro, and are not hand-wired.
fn hand_wired_rows() -> (Counts, BTreeSet<String>) {
    let mut counts = Counts::new();
    let mut keys = BTreeSet::new();
    for (dir, ty) in [
        ("omniphony-renderer/renderer/src", "OptionSpec"),
        ("omniphony-renderer/host_audio/src", "HostOptionSpec"),
    ] {
        for (rel, scanned) in scanned_files(dir) {
            let mut n = 0;
            for key in rows_in(&rel, &scanned, ty) {
                assert!(
                    keys.insert(key.clone()),
                    "{rel}: the row `{key}` is written twice"
                );
                n += 1;
            }
            if n > 0 {
                counts.insert((HAND_WIRED_ROW.to_owned(), rel), n);
            }
        }
    }
    (counts, keys)
}

/// The keys of the `ty { … }` rows written by hand in one file.
fn rows_in(rel: &str, scanned: &Scanned, ty: &str) -> Vec<String> {
    let code = &scanned.code;
    let mut keys = Vec::new();
    // Macros whose body writes a row: `declared_options!` declares rows,
    // any other builds hand-written ones, one per invocation.
    let mut macros = Vec::new();
    for at in word_positions(code, "macro_rules") {
        let name_at = at + code[at..].find('!').expect("a macro name") + 1;
        let rest = &code[name_at..];
        let name = ident_at(code, name_at + rest.len() - rest.trim_start().len());
        let open = at + code[at..].find('{').expect("a macro body");
        let span = at..closing_brace(code.as_bytes(), open);
        let writes_rows = word_positions(&code[span.clone()], ty).any(|k| {
            code[span.start + k + ty.len()..]
                .trim_start()
                .starts_with('{')
        });
        macros.push((name.to_owned(), span, writes_rows));
    }
    let in_macro = |at: usize| macros.iter().any(|(_, span, _)| span.contains(&at));
    for at in word_positions(code, ty) {
        let after = code[at + ty.len()..].trim_start();
        let before = code[..at].trim_end();
        let declaration = ["struct", "impl", "for"]
            .iter()
            .any(|w| before.ends_with(w));
        if !after.starts_with('{') || declaration || in_macro(at) {
            continue;
        }
        let open = at + code[at..].find('{').expect("checked above");
        let close = closing_brace(code.as_bytes(), open);
        let key_at = code[open..close]
            .find("key:")
            .unwrap_or_else(|| panic!("{rel}: a {ty} literal without a key"));
        let key = string_literals(scanned, open + key_at..close)
            .first()
            .map(|(_, key)| (*key).to_owned())
            .unwrap_or_else(|| panic!("{rel}: a {ty} key that is not a literal"));
        keys.push(key);
    }
    for (name, _, writes_rows) in &macros {
        if !writes_rows || name == "declared_options" {
            continue;
        }
        for at in word_positions(code, name) {
            if in_macro(at) || !code[at + name.len()..].starts_with('!') {
                continue;
            }
            let open = at + name.len() + 1;
            let end = statement_end(code.as_bytes(), open)
                .or_else(|| code[open..].find(')').map(|k| open + k))
                .unwrap_or(code.len());
            let key = string_literals(scanned, open..end)
                .first()
                .map(|(_, key)| (*key).to_owned())
                .unwrap_or_else(|| panic!("{rel}: `{name}!` builds a row with no literal key"));
            keys.push(key);
        }
    }
    keys
}

/// The keys of the rows of the `declared_options!` invocation.
fn declared_keys() -> BTreeSet<String> {
    let files = scanned_files("omniphony-renderer/renderer/src/options");
    let scanned = files
        .get("omniphony-renderer/renderer/src/options/declared.rs")
        .expect("the declared options");
    let code = &scanned.code;
    let at = word_positions(code, "declared_options")
        .find(|&at| code[at + "declared_options".len()..].starts_with("! {"))
        .expect("the declared_options! invocation");
    let open = at + code[at..].find('{').expect("an invocation body");
    let close = closing_brace(code.as_bytes(), open);
    // A row is `name: Category… = default => { … }` at the invocation's top
    // level: walk it skipping the rows' bodies.
    let mut keys = BTreeSet::new();
    let mut k = open + 1;
    while k < close {
        let rest = &code[k..close];
        let skip = rest.len() - rest.trim_start().len();
        k += skip;
        if k >= close {
            break;
        }
        let name = ident_at(code, k);
        assert!(
            !name.is_empty(),
            "declared.rs: unexpected text in declared_options!"
        );
        keys.insert(name.to_owned());
        let body_open = k + code[k..].find("=> {").expect("a row body") + 3;
        k = closing_brace(code.as_bytes(), body_open) + 1;
    }
    keys
}

/// The dedicated addresses (each a registry option's alias, or one of
/// [`OTHER_DEDICATED`]) the Studio's core names, per file: each one an
/// option it still sets outside the generic path. Addresses, not
/// functions: folding the commands into one function that still sends
/// every alias is no progress.
fn dedicated_addresses_named(
    constants: &BTreeMap<String, String>,
    dedicated: &BTreeMap<String, &'static str>,
) -> Counts {
    let mut counts = Counts::new();
    for (rel, scanned) in scanned_files(STUDIO_CORE) {
        let n = addresses_in(&scanned, &(0..scanned.code.len()), constants)
            .iter()
            .filter(|addr| dedicated.contains_key(*addr))
            .count();
        if n > 0 {
            counts.insert((DEDICATED_ADDRESS.to_owned(), rel), n);
        }
    }
    counts
}

// ── Baseline ────────────────────────────────────────────────────────────

fn parse_baseline(text: &str) -> Counts {
    let mut counts = Counts::new();
    for (no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [rule, path, n] = fields[..] else {
            panic!("{BASELINE}:{}: expected `rule path count`", no + 1);
        };
        let n: usize = n
            .parse()
            .unwrap_or_else(|_| panic!("{BASELINE}:{}: bad count {n:?}", no + 1));
        counts.insert((rule.to_owned(), path.to_owned()), n);
    }
    counts
}

fn render_baseline(counts: &Counts) -> String {
    let mut out = String::from(
        "# Option registry ratchet baseline (mgth/Omniphony#1068): what the\n\
         # registry workstream has not folded yet, per file. See\n\
         # tests/option_registry_ratchets.rs and docs/live-options-registry.md.\n\
         #\n\
         # Counts only ever go down. After lowering one, regenerate with\n\
         #   UPDATE_OPTION_REGISTRY_BASELINE=1 cargo test --test option_registry_ratchets\n\
         # and commit this file with the change.\n\
         #\n\
         # Totals:\n",
    );
    for rule in [HAND_WIRED_ROW, DEDICATED_ADDRESS] {
        let total: usize = counts
            .iter()
            .filter(|((r, _), _)| r == rule)
            .map(|(_, n)| n)
            .sum();
        let _ = writeln!(out, "#   {rule:<27} {total}");
    }
    let _ = writeln!(out, "#\n# rule                        file   count");
    for ((rule, path), n) in counts {
        let _ = writeln!(out, "{rule:<29} {path} {n}");
    }
    out
}

/// Every registry row is either hand-written or declared, and the scans see
/// each exactly once: the count below measures what it claims to.
#[test]
fn every_registry_row_is_hand_wired_or_declared() {
    let (_, hand) = hand_wired_rows();
    let declared = declared_keys();
    let both: Vec<_> = hand.intersection(&declared).collect();
    assert!(
        both.is_empty(),
        "keys both hand-wired and declared: {both:?}"
    );
    let scanned: BTreeSet<&str> = hand.iter().chain(&declared).map(String::as_str).collect();
    let registry: BTreeSet<&str> = registry_aliases().iter().map(|(key, _)| *key).collect();
    assert_eq!(
        registry.len(),
        registry_aliases().len(),
        "the registry holds a key twice"
    );
    let unseen: Vec<_> = registry.difference(&scanned).collect();
    let extra: Vec<_> = scanned.difference(&registry).collect();
    assert!(
        unseen.is_empty() && extra.is_empty(),
        "the scans of renderer/src and host_audio/src disagree with the registry \
         (LIVE_OPTIONS and HOST_OPTIONS):\n\
         registry rows neither hand-written as an `OptionSpec` or `HostOptionSpec` literal nor \
         declared through `declared_options!`: {unseen:?}\n\
         rows the scans found that the registry lacks: {extra:?}\n\
         Teach tests/option_registry_ratchets.rs the new way rows are written."
    );
}

#[test]
fn option_registry_ratchet() {
    let constants = contract_constants();
    let dedicated = dedicated_addresses(&constants);
    let (mut counts, _) = hand_wired_rows();
    counts.extend(dedicated_addresses_named(&constants, &dedicated));

    let baseline_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(BASELINE);
    let update = std::env::var(UPDATE_VAR).ok();
    let baseline = std::fs::read_to_string(&baseline_path)
        .map(|text| parse_baseline(&text))
        .unwrap_or_default();

    let mut grew = Vec::new();
    let mut shrank = Vec::new();
    let keys: BTreeSet<_> = counts.keys().chain(baseline.keys()).cloned().collect();
    for key in keys {
        let now = counts.get(&key).copied().unwrap_or(0);
        let then = baseline.get(&key).copied().unwrap_or(0);
        let (rule, path) = &key;
        if now > then {
            grew.push(format!("  {rule} {path}: {then} -> {now}"));
        } else if now < then {
            shrank.push(format!("  {rule} {path}: {then} -> {now}"));
        }
    }

    match update.as_deref() {
        Some("allow-increase") => {
            std::fs::write(&baseline_path, render_baseline(&counts)).expect("writing the baseline");
            return;
        }
        Some(_) if grew.is_empty() => {
            std::fs::write(&baseline_path, render_baseline(&counts)).expect("writing the baseline");
            return;
        }
        _ => {}
    }

    let mut message = String::new();
    if !grew.is_empty() {
        let _ = writeln!(
            message,
            "The option registry ratchet grew:\n{}\n\
             - {HAND_WIRED_ROW}: declare the option through `declared_options!` \
             (renderer/src/options/declared.rs) instead of writing an `OptionSpec` by hand.\n\
             - {DEDICATED_ADDRESS}: send the option through \
             `engine::control_option` (/omniphony/control/option) instead of its \
             dedicated address.\n\
             Do not raise the baseline to get a change through.",
            grew.join("\n")
        );
    }
    if !shrank.is_empty() {
        let _ = writeln!(
            message,
            "The option registry ratchet went down, well done:\n{}\n\
             Record it: {UPDATE_VAR}=1 cargo test --test option_registry_ratchets, \
             then commit {BASELINE}.",
            shrank.join("\n")
        );
    }
    assert!(message.is_empty(), "{message}");
}

// ── Studio widget ranges ────────────────────────────────────────────────

/// How a Studio widget shows an option's value.
#[derive(Clone, Copy, Debug)]
enum Unit {
    /// In the option's own unit.
    Same,
    /// Scaled: the option's value is the widget's times this (a percent or
    /// centimetres for 0.01, kilohertz for 1000).
    Times(f64),
    /// In octaves: the option's value is two to the widget's.
    Octaves,
}

impl Unit {
    fn to_option(self, value: f64) -> f64 {
        match self {
            Self::Same => value,
            Self::Times(factor) => value * factor,
            Self::Octaves => value.exp2(),
        }
    }
}

/// What the test makes of one place where the Studio UI writes a numeric
/// registry option.
#[derive(Clone, Copy, Debug)]
enum Bounds {
    /// A widget whose range is two literals (or a type's `MAX`): the last
    /// `a..=b` before `anchor`, text found once in the file just after the
    /// widget, within [`WIDGET_REACH`] bytes and the same function.
    Widget { anchor: &'static str, unit: Unit },
    /// The same, for a widget whose lower bound is a variable: its upper
    /// bound alone is held to the schema.
    Upper { anchor: &'static str, unit: Unit },
    /// A range the core hands the widget, written `(a, b)` just after
    /// `anchor`, text found once in `file` (under `omniphony-studio-egui/`).
    Pair {
        file: &'static str,
        anchor: &'static str,
    },
    /// No literal range to hold to the schema, for the reason given.
    Unchecked(&'static str),
}

struct UiRow {
    /// Path under `omniphony-studio-egui/src/`.
    file: &'static str,
    key: &'static str,
    bounds: Bounds,
}

const fn widget(file: &'static str, key: &'static str, anchor: &'static str) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Widget {
            anchor,
            unit: Unit::Same,
        },
    }
}

const fn widget_in(
    file: &'static str,
    key: &'static str,
    anchor: &'static str,
    unit: Unit,
) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Widget { anchor, unit },
    }
}

const fn upper(file: &'static str, key: &'static str, anchor: &'static str) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Upper {
            anchor,
            unit: Unit::Same,
        },
    }
}

const fn pair(
    file: &'static str,
    key: &'static str,
    core_file: &'static str,
    anchor: &'static str,
) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Pair {
            file: core_file,
            anchor,
        },
    }
}

const fn unchecked(file: &'static str, key: &'static str, why: &'static str) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Unchecked(why),
    }
}

/// How far before its anchor a widget's range may be: a range further up
/// belongs to another widget.
const WIDGET_REACH: usize = 800;

/// The integer fields of the evaluation grids: `grid_field` bounds them by
/// `floor..=u32::MAX`, its callers passing the floor.
const GRID_FIELD: &str = "send(&self.host, value.max(floor) as i32)";

/// The sync settings' ranges, which `SyncSetting::range` hands the widget.
const SYNC_SETTINGS: &str = "core/src/host/commands/resampling.rs";

/// Every place the Studio UI writes a numeric registry option. The test
/// finds these places itself ([`ui_writes`]) and fails on one this table
/// does not classify, or on a row that no longer matches one.
const UI_ROWS: &[UiRow] = &[
    widget(
        "panels/audio.rs",
        "master_gain",
        "self.set_master_gain(value)",
    ),
    unchecked(
        "panels/audio_input.rs",
        "live_input_carrier_channels",
        "a range named by a constant (`input::CARRIER_CHANNELS`)",
    ),
    widget("panels/latency.rs", "latency_target", ".suffix(\" ms\"),"),
    pair(
        "panels/latency.rs",
        "loop_bandwidth_hz",
        SYNC_SETTINGS,
        "Self::LoopBandwidthHz => (",
    ),
    pair(
        "panels/latency.rs",
        "realign_threshold_ms",
        SYNC_SETTINGS,
        "Self::RealignThresholdMs => (",
    ),
    unchecked(
        "panels/room.rs",
        "room_ratio",
        "typed in metres, turned into ratios against the layout",
    ),
    unchecked(
        "panels/room.rs",
        "room_ratio_rear",
        "typed in metres, turned into ratios against the layout",
    ),
    unchecked(
        "panels/room.rs",
        "room_ratio_lower",
        "typed in metres, turned into ratios against the layout",
    ),
    widget_in(
        "panels/room.rs",
        "room_ratio_center_blend",
        "slider.double_clicked() || value.double_clicked()",
        Unit::Times(0.01),
    ),
    widget(
        "panels/audio.rs",
        "auto_gain_ceiling_db",
        "gain::control_auto_gain_ceiling(",
    ),
    widget_in(
        "panels/binaural.rs",
        "binaural_head_radius_m",
        "cmd::control_binaural_head_radius(",
        Unit::Times(0.01),
    ),
    widget(
        "panels/binaural.rs",
        "brir_max_length_s",
        "cmd::control_brir_max_length(",
    ),
    widget(
        "panels/binaural.rs",
        "brir_tail_floor_db",
        "cmd::control_brir_tail_floor(",
    ),
    widget(
        "panels/binaural.rs",
        "brir_room_level_db",
        "cmd::control_brir_room_level(",
    ),
    widget(
        "panels/binaural.rs",
        "binaural_unit_scale_m",
        "cmd::control_binaural_unit_scale(",
    ),
    widget(
        "panels/binaural.rs",
        "reflections_level",
        "cmd::control_binaural_reflections_level(",
    ),
    widget(
        "panels/binaural.rs",
        "reflections_room_width_m",
        "cmd::control_binaural_reflections_room(",
    ),
    widget(
        "panels/binaural.rs",
        "reflections_room_depth_m",
        "cmd::control_binaural_reflections_room(",
    ),
    widget(
        "panels/binaural.rs",
        "reflections_room_height_m",
        "cmd::control_binaural_reflections_room(",
    ),
    widget_in(
        "panels/binaural.rs",
        "reflections_wall_cutoff_hz",
        "cmd::control_binaural_reflections_wall_cutoff(",
        Unit::Times(1000.0),
    ),
    widget(
        "panels/binaural.rs",
        "reverb_level",
        "cmd::control_binaural_reverb_level(",
    ),
    widget(
        "panels/binaural.rs",
        "reverb_rt60_s",
        "cmd::control_binaural_reverb_rt60(",
    ),
    widget(
        "panels/binaural.rs",
        "reverb_size",
        "cmd::control_binaural_reverb_size(",
    ),
    // One row for both bands: `decay_ratio_row` takes the band's command.
    widget_in(
        "panels/binaural.rs",
        "reverb_rt60_low_ratio",
        "send(&self.host, 2f32.powf(octaves))",
        Unit::Octaves,
    ),
    widget_in(
        "panels/binaural.rs",
        "reverb_rt60_high_ratio",
        "send(&self.host, 2f32.powf(octaves))",
        Unit::Octaves,
    ),
    widget(
        "panels/binaural.rs",
        "binaural_lfe_gain_db",
        "self.set_option(KEY,",
    ),
    unchecked(
        "panels/binaural.rs",
        "head_tracking_sony_port",
        "a text field; the command parses the port",
    ),
    widget(
        "panels/binaural.rs",
        "head_tracking_smoothing",
        "cmd::control_head_tracking_smoothing(",
    ),
    widget_in(
        "panels/drc.rs",
        "drc_weight",
        "engine::control_drc_weight(",
        Unit::Times(0.01),
    ),
    widget(
        "panels/drc.rs",
        "dialogue_gain_db",
        "self.set_option(\"dialogue_gain_db\"",
    ),
    widget(
        "panels/hybrid.rs",
        "hybrid_curve_smoothing",
        "render::control_hybrid_curve_smoothing(",
    ),
    widget(
        "panels/renderer.rs",
        "evaluation_object_size_intervals",
        "render::control_render_evaluation_object_size_intervals(",
    ),
    upper(
        "panels/renderer.rs",
        "evaluation_cartesian_x_size",
        GRID_FIELD,
    ),
    upper(
        "panels/renderer.rs",
        "evaluation_cartesian_y_size",
        GRID_FIELD,
    ),
    upper(
        "panels/renderer.rs",
        "evaluation_cartesian_z_size",
        GRID_FIELD,
    ),
    upper(
        "panels/renderer.rs",
        "evaluation_cartesian_z_neg_size",
        GRID_FIELD,
    ),
    upper("panels/renderer.rs", "vbap_azimuth_resolution", GRID_FIELD),
    upper(
        "panels/renderer.rs",
        "vbap_elevation_resolution",
        GRID_FIELD,
    ),
    upper("panels/renderer.rs", "vbap_distance_res", GRID_FIELD),
    widget(
        "panels/renderer.rs",
        "vbap_distance_max",
        "render::control_render_evaluation_polar_distance_max(",
    ),
    widget(
        "panels/renderer.rs",
        "distance_diffuse_threshold",
        "render::control_distance_diffuse_threshold(",
    ),
    widget(
        "panels/renderer.rs",
        "distance_diffuse_curve",
        "render::control_distance_diffuse_curve(",
    ),
    widget(
        "panels/renderer.rs",
        "sample_ramp_stride",
        "serde_json::json!(stride.round() as i64)",
    ),
    widget(
        "panels/renderer.rs",
        "crossover_fir_transition_ratio",
        "serde_json::json!(ratio as f64)",
    ),
];

/// A Studio range that differs from the published schema today, recorded as
/// it is: `(file, key, [widget min, widget max])` in the option's unit.
/// Which side is right is a behaviour decision. The list only shrinks: a new
/// difference fails, and so does an entry that no longer differs (remove
/// it) or now differs otherwise.
const KNOWN_DRIFT: &[(&str, &str, [f64; 2])] = &[
    ("panels/audio.rs", "master_gain", [0.0, 2.0]),
    ("panels/binaural.rs", "binaural_unit_scale_m", [0.1, 10.0]),
    ("panels/binaural.rs", "brir_max_length_s", [0.0, 5.0]),
    ("panels/binaural.rs", "brir_tail_floor_db", [30.0, 90.0]),
    ("panels/binaural.rs", "head_tracking_smoothing", [0.0, 0.99]),
    ("panels/binaural.rs", "reverb_rt60_s", [0.1, 1.5]),
    ("panels/renderer.rs", "distance_diffuse_curve", [0.5, 2.0]),
    (
        "panels/renderer.rs",
        "distance_diffuse_threshold",
        [0.1, 2.0],
    ),
    // Bounded by a type's `MAX`, above the schema's: the engine clamps.
    ("panels/latency.rs", "latency_target", [1.0, f64::MAX]),
    (
        "panels/renderer.rs",
        "evaluation_object_size_intervals",
        [0.0, U32_MAX],
    ),
    ("panels/renderer.rs", "vbap_distance_max", [0.01, F32_MAX]),
    // `grid_field`'s `floor..=u32::MAX`: the upper bound alone is read, the
    // lower recorded as the schema's.
    (
        "panels/renderer.rs",
        "evaluation_cartesian_x_size",
        [1.0, U32_MAX],
    ),
    (
        "panels/renderer.rs",
        "evaluation_cartesian_y_size",
        [1.0, U32_MAX],
    ),
    (
        "panels/renderer.rs",
        "evaluation_cartesian_z_size",
        [1.0, U32_MAX],
    ),
    (
        "panels/renderer.rs",
        "evaluation_cartesian_z_neg_size",
        [0.0, U32_MAX],
    ),
    (
        "panels/renderer.rs",
        "vbap_azimuth_resolution",
        [1.0, U32_MAX],
    ),
    (
        "panels/renderer.rs",
        "vbap_elevation_resolution",
        [1.0, U32_MAX],
    ),
    ("panels/renderer.rs", "vbap_distance_res", [1.0, U32_MAX]),
];

const U32_MAX: f64 = u32::MAX as f64;
const F32_MAX: f64 = f32::MAX as f64;

/// A bound as a reader would write it.
fn bound(value: f64) -> String {
    if value.abs() >= 1e9 {
        format!("{value:e}")
    } else {
        // The schema's bounds are `f32`s widened: print them as written.
        format!("{}", value as f32)
    }
}

const STUDIO_UI: &str = "omniphony-studio-egui/src";
const STUDIO_CORE: &str = "omniphony-studio-egui/core/src";
/// Where the Studio's commands and their helpers live.
const STUDIO_COMMANDS: &str = "omniphony-studio-egui/core/src/host";
/// Where a core function that sends the generic address without naming a
/// key gets the key it sends.
#[derive(Clone, Copy, Debug)]
enum KeySource {
    /// An argument: the keys its callers name are the ones it writes.
    Caller,
    /// Elsewhere (a method the scan does not follow): these keys.
    Keys(&'static [&'static str]),
}

/// The core functions that send the generic address naming no key. Any
/// other fails the test: a write the scan cannot see is a widget it cannot
/// hold to the schema.
const KEYS_ELSEWHERE: &[(&str, KeySource)] = &[
    // The generic command itself.
    ("control_option", KeySource::Caller),
    // `SyncSetting::key()`.
    (
        "set_sync_setting",
        KeySource::Keys(&["loop_bandwidth_hz", "realign_threshold_ms"]),
    ),
];

/// The registry keys each Studio command function writes, by name: through
/// a dedicated address, or through the generic address naming the key (a
/// literal, or a `&str` constant), directly or through the functions it
/// calls; and the problems met. Free functions of `core/src/host/` only: a
/// method's name (`key`, `as_str`) says too little to follow, so a method
/// that sends an option's address is a problem, and so is a function that
/// sends the generic address naming no key ([`KEYS_ELSEWHERE`]). The rest
/// of the core reads the renderer's state rather than writing it.
fn core_writes(
    constants: &BTreeMap<String, String>,
    dedicated: &BTreeMap<String, &'static str>,
    keys: &BTreeSet<String>,
) -> (BTreeMap<String, BTreeSet<String>>, Vec<String>) {
    let files = scanned_files(STUDIO_COMMANDS);
    let generic: BTreeSet<&str> = ["CONTROL_OPTION", "CONTROL_OPTIONS"]
        .iter()
        .map(|name| constants[*name].as_str())
        .collect();
    let elsewhere: BTreeMap<&str, KeySource> = KEYS_ELSEWHERE.iter().copied().collect();
    let forwarders: BTreeSet<&str> = KEYS_ELSEWHERE
        .iter()
        .filter(|(_, source)| matches!(source, KeySource::Caller))
        .map(|(name, _)| *name)
        .collect();
    let mut problems = Vec::new();
    // `const NAME: &str = "key";` anywhere in the core.
    let mut key_consts = BTreeMap::new();
    for scanned in files.values() {
        for at in word_positions(&scanned.code, "const") {
            let rest = &scanned.code[at + "const".len()..];
            let name_at = at + "const".len() + (rest.len() - rest.trim_start().len());
            let name = ident_at(&scanned.code, name_at);
            let Some(semi) = statement_end(scanned.code.as_bytes(), name_at) else {
                continue;
            };
            if let [(_, value)] = string_literals(scanned, name_at..semi)[..]
                && keys.contains(value)
            {
                key_consts.insert(name.to_owned(), value.to_owned());
            }
        }
    }
    let mut direct: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut calls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (rel, scanned) in &files {
        for f in functions(scanned) {
            let mut written = BTreeSet::new();
            let mut named = BTreeSet::new();
            let mut sends_generic = false;
            for addr in addresses_in(scanned, &f.body, constants) {
                if let Some(key) = dedicated.get(&addr) {
                    written.insert((*key).to_owned());
                }
                sends_generic |= generic.contains(addr.as_str());
            }
            if f.method {
                if sends_generic || !written.is_empty() {
                    problems.push(format!(
                        "{rel}: the method `{}` sends an option's address; the scan \
                         follows free functions only: send it from a free function",
                        f.name
                    ));
                }
                continue;
            }
            for (_, literal) in string_literals(scanned, f.body.clone()) {
                if keys.contains(literal) {
                    named.insert(literal.to_owned());
                }
            }
            let code = &scanned.code[f.body.clone()];
            let mut called = BTreeSet::new();
            for (k, c) in code.char_indices() {
                if !c.is_ascii_alphabetic() && c != '_' {
                    continue;
                }
                if k > 0 && is_ident(code.as_bytes()[k - 1]) {
                    continue;
                }
                let word = ident_at(code, k);
                if let Some(key) = key_consts.get(word) {
                    named.insert(key.clone());
                }
                if code[k + word.len()..].trim_start().starts_with('(') {
                    called.insert(word.to_owned());
                }
            }
            let forwards = called.iter().any(|name| forwarders.contains(name.as_str()));
            if sends_generic || forwards {
                match elsewhere.get(f.name.as_str()) {
                    Some(KeySource::Keys(listed)) => {
                        written.extend(listed.iter().map(|key| (*key).to_owned()));
                    }
                    Some(KeySource::Caller) => {}
                    None if named.is_empty() => problems.push(format!(
                        "{rel}: `{}` sends the generic option address naming no key: \
                         name it, or list where the key comes from in KEYS_ELSEWHERE",
                        f.name
                    )),
                    None => written.extend(named),
                }
            }
            direct.entry(f.name.clone()).or_default().extend(written);
            calls.entry(f.name).or_default().extend(called);
        }
    }
    for name in elsewhere.keys() {
        if !direct.contains_key(*name) {
            problems.push(format!(
                "KEYS_ELSEWHERE names `{name}`, which is no function of {STUDIO_COMMANDS}"
            ));
        }
    }
    // Through the core functions each one calls, to a fixed point.
    let mut writes = direct;
    loop {
        let mut changed = false;
        let names: Vec<String> = writes.keys().cloned().collect();
        for name in names {
            let reached: BTreeSet<String> = calls[&name]
                .iter()
                .filter_map(|callee| writes.get(callee))
                .flatten()
                .cloned()
                .collect();
            let own = writes.get_mut(&name).expect("listed");
            let before = own.len();
            own.extend(reached);
            changed |= own.len() != before;
        }
        if !changed {
            break;
        }
    }
    (writes, problems)
}

/// Every `(file, key)` where the Studio UI writes or names a numeric
/// registry option: it names a core function that writes it (`module::fn`,
/// called or passed), or the key itself.
fn ui_writes(
    core: &BTreeMap<String, BTreeSet<String>>,
    numeric: &BTreeSet<String>,
) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for (rel, scanned) in scanned_files(STUDIO_UI) {
        let file = rel
            .strip_prefix(&format!("{STUDIO_UI}/"))
            .expect("under the UI crate")
            .to_owned();
        for (k, _) in scanned.code.match_indices("::") {
            let name = ident_at(&scanned.code, k + 2);
            if let Some(keys) = core.get(name) {
                for key in keys.intersection(numeric) {
                    out.insert((file.clone(), key.clone()));
                }
            }
        }
        for (_, literal) in string_literals(&scanned, 0..scanned.code.len()) {
            if numeric.contains(literal) {
                out.insert((file.clone(), literal.to_owned()));
            }
        }
    }
    out
}

/// The range a row's widget spans, in the option's unit: `(None, max)` for
/// an [`Bounds::Upper`] row.
fn read_bounds(
    row: &UiRow,
    files: &BTreeMap<String, Scanned>,
) -> Result<(Option<f64>, f64), String> {
    let found_once = |scanned: &Scanned, path: &str, anchor: &str| {
        let hits: Vec<usize> = scanned
            .text
            .match_indices(anchor)
            .map(|(at, _)| at)
            .collect();
        match hits[..] {
            [at] => Ok(at),
            _ => Err(format!(
                "{path}: the anchor {anchor:?} of `{}` occurs {} times, not once",
                row.key,
                hits.len()
            )),
        }
    };
    let (anchor, unit, upper_only) = match row.bounds {
        Bounds::Widget { anchor, unit } => (anchor, unit, false),
        Bounds::Upper { anchor, unit } => (anchor, unit, true),
        Bounds::Pair { file, anchor } => {
            let path = repo_root().join("omniphony-studio-egui").join(file);
            let source = std::fs::read_to_string(&path)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            let scanned = scan(&source);
            let at = found_once(&scanned, file, anchor)?;
            let after = &scanned.code[at + anchor.len()..];
            let close = after
                .find(')')
                .ok_or_else(|| format!("{file}: no `)` after {anchor:?}"))?;
            let values: Vec<Option<f64>> = after[..close].split(',').map(parse_number).collect();
            return match values[..] {
                [Some(lo), Some(hi)] => Ok((Some(lo), hi)),
                _ => Err(format!(
                    "{file}: `{}` is not two literals after {anchor:?}",
                    after[..close].trim()
                )),
            };
        }
        Bounds::Unchecked(_) => unreachable!("not read"),
    };
    let path = format!("{STUDIO_UI}/{}", row.file);
    let scanned = files
        .get(&path)
        .ok_or_else(|| format!("UI_ROWS names {path}, which does not exist"))?;
    let at = found_once(scanned, &path, anchor)?;
    let function = functions(scanned)
        .into_iter()
        .find(|f| f.body.contains(&at))
        .ok_or_else(|| format!("{path}: the anchor {anchor:?} is outside any function"))?;
    let from = function.body.start.max(at.saturating_sub(WIDGET_REACH));
    let [(lo_text, lo), (hi_text, hi)] = last_range(&scanned.code, from, at).ok_or_else(|| {
        format!(
            "{path}: no `..=` range within {WIDGET_REACH} bytes before {anchor:?} in `{}` for `{}`",
            function.name, row.key
        )
    })?;
    let not_literal = |text: &str| {
        format!(
            "{path}: `{}`'s range bound `{text}` before {anchor:?} is not a literal: \
             write the schema's bounds, or make the row `unchecked` and say why",
            row.key
        )
    };
    let hi = hi.ok_or_else(|| not_literal(&hi_text))?;
    let lo = match (lo, upper_only) {
        (_, true) => None,
        (Some(lo), false) => Some(unit.to_option(lo)),
        (None, false) => return Err(not_literal(&lo_text)),
    };
    Ok((lo, unit.to_option(hi)))
}

fn same(a: f64, b: f64) -> bool {
    (a as f32) == (b as f32) || (a - b).abs() <= 1e-6 * a.abs().max(b.abs())
}

#[test]
fn studio_widget_ranges_follow_the_schema() {
    let constants = contract_constants();
    let dedicated = dedicated_addresses(&constants);
    let schema = published_schema();
    let keys: BTreeSet<String> = schema.keys().cloned().collect();
    let numeric: BTreeSet<String> = schema
        .iter()
        .filter(|(_, entry)| entry.get("min").is_some() && entry.get("max").is_some())
        .map(|(key, _)| key.clone())
        .collect();
    let (core, mut problems) = core_writes(&constants, &dedicated, &keys);
    let found = ui_writes(&core, &numeric);
    assert!(
        found.len() >= 20,
        "found only {} places where the Studio UI writes a numeric option: the scan broke",
        found.len()
    );

    let listed: BTreeSet<(String, String)> = UI_ROWS
        .iter()
        .map(|row| (row.file.to_owned(), row.key.to_owned()))
        .collect();
    for (file, key) in found.difference(&listed) {
        problems.push(format!(
            "{STUDIO_UI}/{file} writes `{key}`, which UI_ROWS does not classify: \
             add a `widget` row naming the call that sends the widget's value, \
             or an `unchecked` row saying why it has no literal range"
        ));
    }
    for (file, key) in listed.difference(&found) {
        problems.push(format!(
            "UI_ROWS lists `{key}` in {STUDIO_UI}/{file}, which no longer writes it: remove the row"
        ));
    }

    let mut seen = BTreeSet::new();
    for row in UI_ROWS {
        if !seen.insert((row.file, row.key)) {
            problems.push(format!("UI_ROWS lists `{}` in {} twice", row.key, row.file));
        }
    }

    let files = scanned_files(STUDIO_UI);
    let mut drift = BTreeMap::new();
    // Rows whose widget could not be read: their drift is unknown, not gone.
    let mut unread = BTreeSet::new();
    for row in UI_ROWS {
        let id = (row.file.to_owned(), row.key.to_owned());
        if let Bounds::Unchecked(why) = row.bounds {
            if why.trim().is_empty() {
                problems.push(format!(
                    "UI_ROWS leaves `{}` unchecked without a reason",
                    row.key
                ));
            }
            continue;
        }
        let bounds = schema
            .get(row.key)
            .and_then(|entry| Some((entry.get("min")?.as_f64()?, entry.get("max")?.as_f64()?)));
        let Some((min, max)) = bounds else {
            problems.push(format!(
                "UI_ROWS holds `{}` to a range the schema does not publish",
                row.key
            ));
            unread.insert(id);
            continue;
        };
        match read_bounds(row, &files) {
            Ok((lo, hi)) => {
                // An `Upper` row reads its upper bound only.
                let lo = lo.unwrap_or(min);
                if !(same(lo, min) && same(hi, max)) {
                    drift.insert(id, [lo, hi, min, max]);
                }
            }
            Err(problem) => {
                problems.push(problem);
                unread.insert(id);
            }
        }
    }

    let known: BTreeMap<(String, String), [f64; 2]> = KNOWN_DRIFT
        .iter()
        .map(|(file, key, range)| (((*file).to_owned(), (*key).to_owned()), *range))
        .collect();
    for ((file, key), [lo, hi, min, max]) in &drift {
        match known.get(&(file.clone(), key.clone())) {
            Some([klo, khi]) if same(*klo, *lo) && same(*khi, *hi) => {}
            Some([klo, khi]) => problems.push(format!(
                "{STUDIO_UI}/{file}: `{key}` spans {}..={}, KNOWN_DRIFT records \
                 {}..={} (schema {}..={}): give the widget the schema's range",
                bound(*lo),
                bound(*hi),
                bound(*klo),
                bound(*khi),
                bound(*min),
                bound(*max)
            )),
            None => problems.push(format!(
                "{STUDIO_UI}/{file}: `{key}` spans {}..={}, the schema {}..={}: \
                 give the widget the schema's range (KNOWN_DRIFT only shrinks)",
                bound(*lo),
                bound(*hi),
                bound(*min),
                bound(*max)
            )),
        }
    }
    for (file, key) in known.keys() {
        let row = (file.clone(), key.clone());
        if !drift.contains_key(&row) && !unread.contains(&row) {
            problems.push(format!(
                "{STUDIO_UI}/{file}: `{key}` follows the schema now: remove it from KNOWN_DRIFT"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
