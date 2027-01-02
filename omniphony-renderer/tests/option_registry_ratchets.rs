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
//! The ranges that already differ are listed in [`KNOWN_DRIFT`], the widget's
//! and the schema's, so that a change on either side fails: which side is
//! right is a behaviour decision, not this test's. A bound is a literal only
//! when it is the whole operand of `..=`. The exceptions it
//! allows are counted like the rest, against this file (`known-drift`,
//! `unchecked-ui-row`, `extra-ui-site`), so that they only shrink. The same
//! widgets' steps and defaults are held to the schema in
//! [`steps_and_defaults`], with exceptions of their own (`known-step-drift`,
//! `known-default-drift`, `unchecked-ui-step`).
//!
//! The scans are lexical, not a parse: comments and test-only items
//! (`#[cfg(test)]` or `#[cfg(all(…, test, …))]` items, fields and variants,
//! and the files of out-of-line test modules) are skipped. They are
//! tripwires, not proofs: cross-checked against the registry itself where
//! they can be, so that a scan that stops seeing what it counts fails
//! instead of passing, and read by the reviewer of any change that lowers a
//! count. An address is composed from a prefix (a contract constant, or a
//! literal spelling one, whole or opening a format string) and a literal
//! tail within one function, or across one call (a helper taking or
//! returning the tail), or for the count with a file-level table; a tail
//! made by a local `macro_rules!` or held in a variable across functions is
//! not seen. A key held in a `&str` constant counts once where it is
//! declared, as its literal did, or once per write through its name when two
//! or more are seen in its function or file: a use in another file, through
//! a `use … as` alias or a format capture is not followed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use renderer::options::{LIVE_OPTIONS, LegacyAddr};

#[path = "option_registry_ratchets/steps_and_defaults.rs"]
mod steps_and_defaults;

const BASELINE: &str = "tests/option-registry-baseline.txt";
const UPDATE_VAR: &str = "UPDATE_OPTION_REGISTRY_BASELINE";

const HAND_WIRED_ROW: &str = "hand-wired-row";
const DEDICATED_ADDRESS: &str = "dedicated-address";
/// The exceptions [`studio_widget_ranges_follow_the_schema`] allows, which
/// only shrink: entries of [`KNOWN_DRIFT`], `unchecked` rows of
/// [`UI_ROWS`], and places beyond the first in [`UI_SITES`].
const KNOWN_DRIFT_RULE: &str = "known-drift";
const UNCHECKED_UI_ROW: &str = "unchecked-ui-row";
const EXTRA_UI_SITE: &str = "extra-ui-site";
/// The exceptions [`steps_and_defaults`] allows, written in [`STEPS_FILE`].
const KNOWN_STEP_DRIFT_RULE: &str = "known-step-drift";
const KNOWN_DEFAULT_DRIFT_RULE: &str = "known-default-drift";
const UNCHECKED_UI_STEP: &str = "unchecked-ui-step";
/// Where those exceptions are written.
const THIS_FILE: &str = "omniphony-renderer/tests/option_registry_ratchets.rs";
const STEPS_FILE: &str = "omniphony-renderer/tests/option_registry_ratchets/steps_and_defaults.rs";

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
    test_modules: Vec<TestModule>,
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

/// Whether an attribute (its text inside `#[…]`, spaces removed) keeps its
/// item out of every build but the tests': `cfg(test)`, or a `cfg(all(…))`
/// one of whose terms is `test`. `cfg(any(test, …))` is not: the item builds
/// outside the tests too.
fn test_only(attr: &str) -> bool {
    if attr == "cfg(test)" {
        return true;
    }
    let Some(terms) = attr
        .strip_prefix("cfg(all(")
        .and_then(|rest| rest.strip_suffix("))"))
    else {
        return false;
    };
    let mut depth = 0usize;
    let mut term = String::new();
    for c in terms.chars().chain(std::iter::once(',')) {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if term == "test" {
                    return true;
                }
                term.clear();
                continue;
            }
            _ => {}
        }
        term.push(c);
    }
    false
}

/// The keywords that open an item (as opposed to a field, a variant or an
/// expression).
const ITEM_KEYWORDS: &[&str] = &[
    "fn",
    "mod",
    "impl",
    "struct",
    "enum",
    "union",
    "const",
    "static",
    "use",
    "type",
    "trait",
    "unsafe",
    "async",
    "extern",
    "macro_rules",
    "let",
];

/// Where a field, a variant or a statement that starts at `from` ends: the
/// first `,` or `;`, or the `}` closing its container, outside parentheses,
/// brackets, braces and, with `angle` (a field's type), angle brackets.
fn field_end(code: &[u8], from: usize, angle: bool) -> usize {
    let mut depth = 0usize;
    let mut k = from;
    while k < code.len() {
        match code[k] {
            b'-' | b'=' if code.get(k + 1) == Some(&b'>') => k += 1,
            b'<' if angle => depth += 1,
            b'>' if angle => depth = depth.saturating_sub(1),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'}' if depth == 0 => return k,
            b'}' => depth -= 1,
            b',' | b';' if depth == 0 => return k + 1,
            _ => {}
        }
        k += 1;
    }
    code.len()
}

/// An out-of-line test module a file declares: its name, or the file its
/// `#[path]` names (relative to the declaring file's directory).
enum TestModule {
    Named(String),
    Path(String),
}

/// Blank every item, field or variant under a test-only `cfg`
/// ([`test_only`]), and return the out-of-line test modules it declares
/// (`mod tests;`), whose files are skipped too.
fn blank_test_items(scanned: &mut Scanned) -> Vec<TestModule> {
    let mut modules = Vec::new();
    let mut pending_path: Option<(usize, Option<String>)> = None;
    let mut from = 0;
    while let Some(at) = scanned.code[from..].find("#[").map(|p| from + p) {
        let code = scanned.code.as_bytes();
        let close = |open: usize| {
            let mut depth = 0usize;
            for (k, &c) in code.iter().enumerate().skip(open) {
                match c {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return k;
                        }
                    }
                    _ => {}
                }
            }
            code.len() - 1
        };
        let attr_end = close(at + 1);
        if attr_end < at + 2 {
            break;
        }
        let attr: String = scanned.code[at + 2..attr_end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let path_of = |start: usize, end: usize| {
            scanned.text[start..end]
                .split('"')
                .nth(1)
                .map(str::to_owned)
        };
        if !test_only(&attr) {
            // A `#[path]` before the `cfg` belongs to the same item.
            if attr.starts_with("path=") {
                pending_path = Some((attr_end + 1, path_of(at, attr_end)));
            }
            from = attr_end + 1;
            continue;
        }
        // Past the other attributes, noting a `#[path = "…"]`.
        let mut k = attr_end + 1;
        let mut path = pending_path
            .take()
            .filter(|(end, _)| scanned.code[*end..at].trim().is_empty())
            .and_then(|(_, path)| path);
        loop {
            let rest = &scanned.code[k..];
            k += rest.len() - rest.trim_start().len();
            if !scanned.code[k..].starts_with("#[") {
                break;
            }
            let end = close(k + 1);
            let text: String = scanned.code[k + 2..end]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            if text.starts_with("path=") {
                path = path_of(k, end);
            }
            k = end + 1;
        }
        // Past the visibility.
        let rest = &scanned.code[k..];
        if let Some(after) = rest.strip_prefix("pub") {
            k += 3;
            if after.trim_start().starts_with('(') {
                k += after.find(')').map_or(0, |p| p + 1);
            }
        }
        let rest = &scanned.code[k..];
        k += rest.len() - rest.trim_start().len();
        let word = ident_at(&scanned.code, k);
        let end = if ITEM_KEYWORDS.contains(&word) {
            match item_end(code, k) {
                Some(e) if code[e] == b'{' => closing_brace(code, e) + 1,
                Some(e) => {
                    if word == "mod" {
                        let name = scanned.code[k + 3..e].trim().to_owned();
                        modules.push(match path.take() {
                            Some(path) => TestModule::Path(path),
                            None => TestModule::Named(name),
                        });
                    }
                    e + 1
                }
                None => code.len(),
            }
        } else {
            // A field is `name: Type<…>`; anything else is an expression,
            // where `<` compares.
            let field = scanned.code[k + word.len()..].trim_start().starts_with(':')
                && !scanned.code[k + word.len()..]
                    .trim_start()
                    .starts_with("::");
            field_end(code, k, field)
        };
        let blanked: String = scanned.code[at..end]
            .bytes()
            .map(|c| blank_byte(c) as char)
            .collect();
        scanned.code.replace_range(at..end, &blanked);
        scanned.text.replace_range(at..end, &blanked);
        from = end;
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
    // A bound is a literal only when it is the whole operand: what comes
    // before the low one opens or separates (`(`, `,`, `[`, `{`, `=`, a
    // field's `:`, an arm's `=>`), what follows the high one closes or ends
    // (`)`, `,`, `]`, `}`, `;`). Else it is part of an expression
    // (`1.0..=32.0 * 2.0`), not a literal.
    let before = left[..lo_start].trim_end();
    let lo_whole = before.ends_with(['(', ',', '[', '{', '=', ':']) && !before.ends_with("::")
        || before.ends_with("=>");
    let hi_whole = right[skip + hi_len..]
        .trim_start()
        .starts_with([')', ',', ']', '}', ';']);
    let lo_value = parse_number(&lo).filter(|_| lo_whole);
    let hi_value = parse_number(&hi).filter(|_| hi_whole);
    let lo = if lo_whole { lo } else { format!("…{lo}") };
    let hi = if hi_whole { hi } else { format!("{hi}…") };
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
            match module {
                TestModule::Named(name) => {
                    skipped.push(format!("{base}/{name}.rs"));
                    skipped.push(format!("{base}/{name}/"));
                }
                TestModule::Path(path) => skipped.push(normalized(&format!("{dir}/{path}"))),
            }
        }
    }
    scanned.retain(|rel, _| {
        !skipped
            .iter()
            .any(|skip| rel == skip || (skip.ends_with('/') && rel.starts_with(skip.as_str())))
    });
    scanned
}

/// A `/`-separated path with its `.` and `..` segments resolved.
fn normalized(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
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

/// The names that stand for addresses in one file, each with the addresses
/// it stands for: the contract's constants, the file's own `const` and
/// `static` items built from them (a constant, a table), and the names
/// `use … as` gives them.
type Names = BTreeMap<String, BTreeSet<String>>;

/// What the address scans know: the names of the contract and every full
/// address worth recognizing when spelled as a literal.
struct Addresses {
    contract: Names,
    /// The contract's values and every dedicated address (a prefixed
    /// alias's included).
    known: BTreeSet<String>,
}

impl Addresses {
    fn new(constants: &BTreeMap<String, String>, dedicated: &BTreeMap<String, &str>) -> Self {
        Self {
            contract: constants
                .iter()
                .map(|(name, value)| (name.clone(), BTreeSet::from([value.clone()])))
                .collect(),
            known: constants
                .values()
                .cloned()
                .chain(dedicated.keys().cloned())
                .collect(),
        }
    }

    /// The names of one file: the contract's, then its own file-level items
    /// and renames, in source order.
    fn names_of(&self, scanned: &Scanned) -> Names {
        let mut names = self.contract.clone();
        let bodies: Vec<std::ops::Range<usize>> =
            functions(scanned).into_iter().map(|f| f.body).collect();
        let code = &scanned.code;
        let mut items: Vec<usize> = word_positions(code, "const")
            .chain(word_positions(code, "static"))
            .chain(word_positions(code, "as"))
            .filter(|at| !bodies.iter().any(|body| body.contains(at)))
            .collect();
        items.sort_unstable();
        for at in items {
            if code[at..].starts_with("as") {
                // `NAME as ALIAS`.
                let before = code[..at].trim_end();
                let start = before
                    .bytes()
                    .rposition(|c| !is_ident(c))
                    .map_or(0, |p| p + 1);
                let after = code[at + 2..].trim_start();
                let alias = ident_at(after, 0);
                if let Some(values) = names.get(&before[start..]).cloned()
                    && !alias.is_empty()
                {
                    names.insert(alias.to_owned(), values);
                }
                continue;
            }
            // An item: `const NAME: …` or `static NAME: …`, not a lifetime
            // (`'static`), a pointer (`*const T`), a const generic
            // (`<const N: usize>`) or a `const fn`.
            if code[..at]
                .trim_end()
                .ends_with(['\'', '*', '<', ',', '&', '('])
            {
                continue;
            }
            let keyword = ident_at(code, at).len();
            let rest = &code[at + keyword..];
            let name_at = at + keyword + (rest.len() - rest.trim_start().len());
            let name = ident_at(code, name_at);
            if name.is_empty()
                || name == "fn"
                || !code[name_at + name.len()..].trim_start().starts_with(':')
            {
                continue;
            }
            let Some(end) = statement_end(code.as_bytes(), name_at) else {
                continue;
            };
            let values = self.addresses_in(scanned, &(name_at + name.len()..end), &names);
            if !values.is_empty() {
                names.insert(name.to_owned(), values);
            }
        }
        names
    }

    /// The addresses a span of code names: each name of `names` it uses
    /// (bare or by a path), each string literal spelling a known address,
    /// and each address it composes from a prefix it names and a literal
    /// tail in the same span (`format!("{}tail", PREFIX)`,
    /// `format!("{PREFIX}tail")`, `PREFIX.to_owned() + "tail"`, a helper
    /// taking the tail).
    fn addresses_in(
        &self,
        scanned: &Scanned,
        span: &std::ops::Range<usize>,
        names: &Names,
    ) -> BTreeSet<String> {
        let mut out = self.spelled_in(scanned, span, names);
        let literals = string_literals(scanned, span.clone());
        for prefix in self.prefixes_in(scanned, span, names) {
            out.extend(self.composed(&prefix, &literals));
        }
        out
    }

    /// The addresses a span names whole: by a name of `names`, or by a
    /// literal spelling a known address. No composition.
    fn spelled_in(
        &self,
        scanned: &Scanned,
        span: &std::ops::Range<usize>,
        names: &Names,
    ) -> BTreeSet<String> {
        let code = &scanned.code[span.clone()];
        let mut out = BTreeSet::new();
        for (k, c) in code.char_indices() {
            if (c.is_ascii_alphabetic() || c == '_')
                && (k == 0 || !is_ident(code.as_bytes()[k - 1]))
                && let Some(values) = names.get(ident_at(code, k))
            {
                out.extend(values.iter().filter(|v| !v.ends_with('/')).cloned());
            }
        }
        for (_, literal) in string_literals(scanned, span.clone()) {
            if self.known.contains(literal) {
                out.insert(literal.to_owned());
            }
        }
        out
    }

    /// The known addresses `prefix` makes with a literal tail among
    /// `literals` (a format string's placeholders dropped).
    fn composed(&self, prefix: &str, literals: &[(usize, &str)]) -> BTreeSet<String> {
        literals
            .iter()
            .map(|(_, literal)| format!("{prefix}{}", strip_placeholders(literal)))
            .filter(|address| self.known.contains(address))
            .collect()
    }

    /// The prefixes a span of code names (bare, by a path, or captured
    /// inline in a format string).
    fn prefixes_in(
        &self,
        scanned: &Scanned,
        span: &std::ops::Range<usize>,
        names: &Names,
    ) -> BTreeSet<String> {
        let code = &scanned.code[span.clone()];
        let mut out = BTreeSet::new();
        for (k, c) in code.char_indices() {
            if (c.is_ascii_alphabetic() || c == '_')
                && (k == 0 || !is_ident(code.as_bytes()[k - 1]))
                && let Some(values) = names.get(ident_at(code, k))
            {
                out.extend(values.iter().filter(|v| v.ends_with('/')).cloned());
            }
        }
        // Spelled as a literal: a known prefix whole (`format!("{}tail",
        // "/…/")`), or opening a format string before a placeholder
        // (`format!("/…/{tail}")`).
        let prefixes: BTreeSet<&String> = names
            .values()
            .flatten()
            .filter(|v| v.ends_with('/'))
            .collect();
        for (_, literal) in string_literals(scanned, span.clone()) {
            for (open, _) in literal.match_indices('{') {
                let name = ident_at(literal, open + 1);
                if let Some(values) = names.get(name)
                    && literal[open + 1 + name.len()..].starts_with('}')
                {
                    out.extend(values.iter().filter(|v| v.ends_with('/')).cloned());
                }
            }
            for prefix in &prefixes {
                if literal == prefix.as_str()
                    || literal
                        .strip_prefix(prefix.as_str())
                        .is_some_and(|rest| rest.starts_with('{') && !rest.starts_with("{{"))
                {
                    out.insert((*prefix).clone());
                }
            }
        }
        out
    }
}

/// The names a span of code calls (`name(`).
fn called_in(code: &str) -> BTreeSet<&str> {
    code.char_indices()
        .filter(|&(k, c)| {
            (c.is_ascii_alphabetic() || c == '_') && (k == 0 || !is_ident(code.as_bytes()[k - 1]))
        })
        .map(|(k, _)| (k, ident_at(code, k)))
        .filter(|&(k, name)| code[k + name.len()..].trim_start().starts_with('('))
        .map(|(_, name)| name)
        .collect()
}

/// A format string without its `{…}` placeholders.
fn strip_placeholders(literal: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for c in literal.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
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
        let key_at = word_positions(&code[open..close], "key")
            .find(|&k| code[open + k + 3..].trim_start().starts_with(':'))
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

/// The keys of the rows every `declared_options!` invocation in
/// `renderer/src` declares, of either form: the flat options and those at a
/// nested path (`@nested`), which `NESTED_ROWS` lists by name.
fn declared_keys() -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for (rel, scanned) in scanned_files("omniphony-renderer/renderer/src") {
        for key in declared_keys_in(&rel, &scanned) {
            assert!(
                keys.insert(key.clone()),
                "{rel}: the option `{key}` is declared twice"
            );
        }
    }
    keys
}

/// The keys the `declared_options!` invocations of one file declare. The
/// macro's own text is no invocation (an arm may expand to one), and test
/// modules are blanked by the scan.
fn declared_keys_in(rel: &str, scanned: &Scanned) -> Vec<String> {
    let code = &scanned.code;
    let macros: Vec<std::ops::Range<usize>> = word_positions(code, "macro_rules")
        .map(|at| {
            let open = at + code[at..].find('{').expect("a macro body");
            at..closing_brace(code.as_bytes(), open)
        })
        .collect();
    let mut keys = Vec::new();
    for at in word_positions(code, "declared_options") {
        let after = code[at + "declared_options".len()..].trim_start();
        if !after.starts_with('!') || macros.iter().any(|span| span.contains(&at)) {
            continue;
        }
        let open = at + code[at..].find('{').expect("an invocation body");
        let close = closing_brace(code.as_bytes(), open);
        // A row is `name: Category… = default => { … }` at the invocation's
        // top level, after the form's tag if it has one: walk it skipping
        // the rows' bodies.
        let mut k = open + 1;
        let rest = &code[k..close];
        if let Some(tagged) = rest.trim_start().strip_prefix("@nested") {
            k = close - tagged.len();
        }
        while k < close {
            let rest = &code[k..close];
            k += rest.len() - rest.trim_start().len();
            if k >= close {
                break;
            }
            let name = ident_at(code, k);
            assert!(
                !name.is_empty(),
                "{rel}: unexpected text in declared_options!: {:?}",
                &code[k..close.min(k + 40)]
            );
            keys.push(name.to_owned());
            let body_open = k
                + code[k..close]
                    .find("=> {")
                    .unwrap_or_else(|| panic!("{rel}: the row `{name}` has no body"))
                + 3;
            k = closing_brace(code.as_bytes(), body_open) + 1;
        }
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
    let addresses = Addresses::new(constants, dedicated);
    let files = scanned_files(STUDIO_CORE);
    // The prefixes each function names, across the core: a helper taking
    // the tail may live in another file than its callers.
    let mut helper_prefixes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // The literals each function spells, for a caller that names the
    // prefix and takes the tail from it (`axis_tail(axis)`).
    let mut helper_literals: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for scanned in files.values() {
        let names = addresses.names_of(scanned);
        for f in functions(scanned) {
            let prefixes = addresses.prefixes_in(scanned, &f.body, &names);
            helper_literals.entry(f.name.clone()).or_default().extend(
                string_literals(scanned, f.body.clone())
                    .into_iter()
                    .map(|(_, literal)| literal.to_owned()),
            );
            helper_prefixes.entry(f.name).or_default().extend(prefixes);
        }
    }
    for (rel, scanned) in files {
        let names = addresses.names_of(&scanned);
        // Spelled anywhere; composed only within one function, where a
        // prefix and a tail make one send (the same tail serves several
        // prefixes across a file).
        let mut found = addresses.spelled_in(&scanned, &(0..scanned.code.len()), &names);
        let functions = functions(&scanned);
        // The literals outside every function: a file-level tail table.
        let file_level: Vec<(usize, &str)> = string_literals(&scanned, 0..scanned.code.len())
            .into_iter()
            .filter(|(at, _)| !functions.iter().any(|f| f.body.contains(at)))
            .collect();
        for f in &functions {
            found.extend(addresses.addresses_in(&scanned, &f.body, &names));
            let literals = string_literals(&scanned, f.body.clone());
            let callees = called_in(&scanned.code[f.body.clone()]);
            // A callee's prefix with this function's tail.
            for callee in &callees {
                for prefix in helper_prefixes.get(*callee).into_iter().flatten() {
                    found.extend(addresses.composed(prefix, &literals));
                }
            }
            // This function's prefix with a callee's tail, or a file-level
            // one.
            let mut tails: Vec<(usize, &str)> = file_level.clone();
            for callee in &callees {
                for literal in helper_literals.get(*callee).into_iter().flatten() {
                    tails.push((0, literal.as_str()));
                }
            }
            for prefix in addresses.prefixes_in(&scanned, &f.body, &names) {
                found.extend(addresses.composed(&prefix, &tails));
            }
        }
        let n = found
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
    for rule in [
        HAND_WIRED_ROW,
        DEDICATED_ADDRESS,
        KNOWN_DRIFT_RULE,
        UNCHECKED_UI_ROW,
        EXTRA_UI_SITE,
        KNOWN_STEP_DRIFT_RULE,
        KNOWN_DEFAULT_DRIFT_RULE,
        UNCHECKED_UI_STEP,
    ] {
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

/// Every invocation of `declared_options!` is read, of either form and
/// however spaced, and neither the macro's own text nor a test module's
/// invocation; a row it declares is not hand-wired, even where
/// `NESTED_ROWS` lists it by name. A fixture, so that both forms stay
/// covered whichever ones the registry happens to use (its reverb and
/// binaural groups use the nested form).
#[test]
fn every_declared_options_invocation_is_read() {
    let source = r#"
macro_rules! declared_options {
    (@nested $($name:ident: $cat:ident = $default:expr => { $($row:tt)* })*) => {
        pub mod nested {
            $(pub const $name: OptionSpec = OptionSpec { key: stringify!($name) };)*
        }
    };
    ($($name:ident: $cat:ident = $default:expr => { $($row:tt)* })*) => {
        declared_options! { expanded: Bool = false => { kind: OptionKind::Bool, } }
    };
}

declared_options! {
    /// A flat row.
    flat_one: Float = 1.0 => {
        kind: OptionKind::Float { min: 0.0, max: 1.0, step: 0.1 },
        set: |live, raw, _env| { Some(format!("{}", 1)) },
    }
    flat_two: Enum(Mode) = Mode::A => { kind: MODE_KIND, }
}

declared_options!{ @nested
    /// A row at a nested path.
    nested_one: Float = 0.25 => {
        live: binaural.reverb.level,
        config: (reverb_cfg / reverb_cfg_mut . level),
        save: always,
        accept: positive,
        kind: UNIT_LEVEL_KIND,
    }
    nested_two: Bool = false => { live: a.b, config: (c), save: unless_default, kind: K, }
}

const NESTED_ROWS: &[OptionSpec] = &[
    OptionSpec { key: "by_hand", kind: OptionKind::Bool },
    nested::nested_one,
    nested::nested_two,
];

#[cfg(test)]
mod proofs {
    declared_options! { @nested proof_only: Bool = false => { kind: K, } }
}
"#;
    let scanned = scan(source);
    assert_eq!(
        declared_keys_in("fixture.rs", &scanned),
        ["flat_one", "flat_two", "nested_one", "nested_two"]
    );
    assert_eq!(rows_in("fixture.rs", &scanned, "OptionSpec"), ["by_hand"]);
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
    let unchecked = UI_ROWS
        .iter()
        .filter(|row| matches!(row.bounds, Bounds::Unchecked(_)))
        .count();
    let extra_sites: usize = UI_SITES.iter().map(|(_, _, n)| n.saturating_sub(1)).sum();
    for (rule, file, n) in [
        (KNOWN_DRIFT_RULE, THIS_FILE, KNOWN_DRIFT.len()),
        (UNCHECKED_UI_ROW, THIS_FILE, unchecked),
        (EXTRA_UI_SITE, THIS_FILE, extra_sites),
        (
            KNOWN_STEP_DRIFT_RULE,
            STEPS_FILE,
            steps_and_defaults::KNOWN_STEP_DRIFT.len(),
        ),
        (
            KNOWN_DEFAULT_DRIFT_RULE,
            STEPS_FILE,
            steps_and_defaults::KNOWN_DEFAULT_DRIFT.len(),
        ),
        (
            UNCHECKED_UI_STEP,
            STEPS_FILE,
            steps_and_defaults::UNCHECKED_STEPS.len(),
        ),
    ] {
        if n > 0 {
            counts.insert((rule.to_owned(), file.to_owned()), n);
        }
    }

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
             - {KNOWN_DRIFT_RULE}, {UNCHECKED_UI_ROW}, {EXTRA_UI_SITE}: give the Studio \
             widget the schema's range, and a row of its own, rather than another exception.\n\
             - {KNOWN_STEP_DRIFT_RULE}, {KNOWN_DEFAULT_DRIFT_RULE}, {UNCHECKED_UI_STEP}: give \
             it the schema's step and default, rather than another exception.\n\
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
    /// Scaled, as the widget's function converts it before sending:
    /// `radius_cm / 100.0` (centimetres), `cutoff_khz * 1000.0`
    /// (kilohertz). The conversion must be written so, once, in that
    /// function, and the factor is read from it ([`scale_factor`]): a
    /// widget that converts otherwise fails rather than being read with a
    /// factor it no longer applies.
    Scaled(&'static str),
    /// In octaves: the option's value is two to the widget's.
    Octaves,
}

impl Unit {
    fn to_option(self, value: f64) -> f64 {
        match self {
            Self::Same => value,
            Self::Scaled(conversion) => {
                value * scale_factor(conversion).expect("checked by read_bounds")
            }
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
    /// A field of an evaluation grid ([`GRID_FIELD`]): its upper bound is
    /// `grid_field`'s, its lower the `floor` its one call naming `sender`
    /// passes (a literal).
    Grid { sender: &'static str },
    /// A range the core hands the widget, written `(a, b)` just after
    /// `anchor` (`Self::Variant => (`), text found once in `file` (under
    /// `omniphony-studio-egui/`). The same variant's arm of `key_method`
    /// must spell the row's key. The widget's file must spell each of
    /// `uses` (how it takes that range), the first binding the range and
    /// the last taking it, in that scope, with nothing in between naming
    /// the bound names ([`pair_range_reaches_widget`]).
    Pair {
        file: &'static str,
        anchor: &'static str,
        key_method: &'static str,
        uses: &'static [&'static str],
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

const fn grid(file: &'static str, key: &'static str, sender: &'static str) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Grid { sender },
    }
}

const fn pair(
    file: &'static str,
    key: &'static str,
    core_file: &'static str,
    anchor: &'static str,
    key_method: &'static str,
    uses: &'static [&'static str],
) -> UiRow {
    UiRow {
        file,
        key,
        bounds: Bounds::Pair {
            file: core_file,
            anchor,
            key_method,
            uses,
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

/// The calls that build a Studio widget, besides any call whose name holds
/// `slider` or ends in `_field`: one between a range and an anchor means the
/// range is another widget's.
const WIDGET_CONSTRUCTORS: &[&str] = &["new", "stepped", "bounded_combo"];

/// The first call in `code` that builds a widget ([`WIDGET_CONSTRUCTORS`]),
/// if any. `new` counts after `Slider::` or `DragValue::` only.
fn widget_call(code: &str) -> Option<&str> {
    code.char_indices().find_map(|(k, c)| {
        if !(c.is_ascii_alphabetic() || c == '_') || (k > 0 && is_ident(code.as_bytes()[k - 1])) {
            return None;
        }
        let name = ident_at(code, k);
        if !code[k + name.len()..].starts_with('(') {
            return None;
        }
        let builds = name.contains("slider")
            || name.ends_with("_field")
            || (name == "new"
                && (code[..k].ends_with("Slider::") || code[..k].ends_with("DragValue::")))
            || (name != "new" && WIDGET_CONSTRUCTORS.contains(&name));
        builds.then_some(name)
    })
}

/// The integer fields of the evaluation grids: `grid_field` bounds them by
/// `floor..=u32::MAX`, its callers passing the floor.
const GRID_FIELD: &str = "send(&self.host, value.max(floor) as i32)";
/// The function [`GRID_FIELD`] is in, and its parameter the callers' floor
/// is.
const GRID_FN: &str = "grid_field";
const GRID_FLOOR: &str = "floor";

/// The sync settings' ranges, which `SyncSetting::range` hands the widget.
const SYNC_SETTINGS: &str = "core/src/host/commands/resampling.rs";
/// The method of `SyncSetting` that names each variant's key.
const SYNC_KEY: &str = "key";
/// How the sync settings' widget takes that range.
const SYNC_WIDGET: &[&str] = &["let (min, max) = setting.range();", ".range(min..=max)"];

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
    // (0, besides the range, unsets it.)
    widget(
        "panels/audio_output.rs",
        "output_sample_rate",
        "audio::set_sample_rate(&self.host, rate)",
    ),
    widget("panels/latency.rs", "latency_target", ".suffix(\" ms\"),"),
    pair(
        "panels/latency.rs",
        "loop_bandwidth_hz",
        SYNC_SETTINGS,
        "Self::LoopBandwidthHz => (",
        SYNC_KEY,
        SYNC_WIDGET,
    ),
    pair(
        "panels/latency.rs",
        "realign_threshold_ms",
        SYNC_SETTINGS,
        "Self::RealignThresholdMs => (",
        SYNC_KEY,
        SYNC_WIDGET,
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
        Unit::Scaled("percent / 100.0"),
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
        Unit::Scaled("radius_cm / 100.0"),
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
        Unit::Scaled("cutoff_khz * 1000.0"),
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
        Unit::Scaled("percent / 100.0"),
    ),
    widget(
        "panels/drc.rs",
        "dialogue_gain_db",
        "self.set_option(\"dialogue_gain_db\"",
    ),
    widget(
        "panels/drc.rs",
        "assumed_dialogue_level_db",
        "self.set_option(\"assumed_dialogue_level_db\"",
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
    grid(
        "panels/renderer.rs",
        "evaluation_cartesian_x_size",
        "render::control_render_evaluation_cartesian_x_size",
    ),
    grid(
        "panels/renderer.rs",
        "evaluation_cartesian_y_size",
        "render::control_render_evaluation_cartesian_y_size",
    ),
    grid(
        "panels/renderer.rs",
        "evaluation_cartesian_z_size",
        "render::control_render_evaluation_cartesian_z_size",
    ),
    grid(
        "panels/renderer.rs",
        "evaluation_cartesian_z_neg_size",
        "render::control_render_evaluation_cartesian_z_neg_size",
    ),
    grid(
        "panels/renderer.rs",
        "vbap_azimuth_resolution",
        "render::control_render_evaluation_polar_azimuth_resolution",
    ),
    grid(
        "panels/renderer.rs",
        "vbap_elevation_resolution",
        "render::control_render_evaluation_polar_elevation_resolution",
    ),
    grid(
        "panels/renderer.rs",
        "vbap_distance_res",
        "render::control_render_evaluation_polar_distance_res",
    ),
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
/// it is, both sides: `(file, key, [widget min, widget max, schema min,
/// schema max])` in the option's unit. Which side is right is a behaviour
/// decision. The list only shrinks: a new difference fails, and so does an
/// entry that no longer differs (remove it) or now differs otherwise, on
/// either side (a schema widened past a widget it already differed from).
const KNOWN_DRIFT: &[(&str, &str, [f64; 4])] = &[
    ("panels/audio.rs", "master_gain", [0.0, 2.0, 0.0, 4.0]),
    (
        "panels/binaural.rs",
        "binaural_unit_scale_m",
        [0.1, 10.0, 0.01, 100.0],
    ),
    (
        "panels/binaural.rs",
        "brir_max_length_s",
        [0.0, 5.0, 0.0, 10.0],
    ),
    (
        "panels/binaural.rs",
        "brir_tail_floor_db",
        [30.0, 90.0, 20.0, 120.0],
    ),
    (
        "panels/binaural.rs",
        "head_tracking_smoothing",
        [0.0, 0.99, 0.0, 0.999],
    ),
    ("panels/binaural.rs", "reverb_rt60_s", [0.1, 1.5, 0.1, 3.0]),
    (
        "panels/renderer.rs",
        "distance_diffuse_curve",
        [0.5, 2.0, 0.0, 100.0],
    ),
    (
        "panels/renderer.rs",
        "distance_diffuse_threshold",
        [0.1, 2.0, 1e-6, 100.0],
    ),
    // Bounded by a type's `MAX`, above the schema's: the engine clamps.
    (
        "panels/latency.rs",
        "latency_target",
        [1.0, f64::MAX, 1.0, 10000.0],
    ),
    (
        "panels/renderer.rs",
        "evaluation_object_size_intervals",
        [0.0, U32_MAX, 0.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "vbap_distance_max",
        [0.01, F32_MAX, 0.01, 1000.0],
    ),
    // `grid_field`'s `floor..=u32::MAX`, each caller passing its floor.
    (
        "panels/renderer.rs",
        "evaluation_cartesian_x_size",
        [1.0, U32_MAX, 1.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "evaluation_cartesian_y_size",
        [1.0, U32_MAX, 1.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "evaluation_cartesian_z_size",
        [1.0, U32_MAX, 1.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "evaluation_cartesian_z_neg_size",
        [0.0, U32_MAX, 0.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "vbap_azimuth_resolution",
        [1.0, U32_MAX, 1.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "vbap_elevation_resolution",
        [1.0, U32_MAX, 1.0, I32_MAX],
    ),
    (
        "panels/renderer.rs",
        "vbap_distance_res",
        [1.0, U32_MAX, 1.0, I32_MAX],
    ),
];

const U32_MAX: f64 = u32::MAX as f64;
const I32_MAX: f64 = i32::MAX as f64;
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
    /// A method of a type in the same directory (`SyncSetting::key`): the
    /// registry keys it spells.
    Method {
        ty: &'static str,
        method: &'static str,
    },
}

/// The core functions that send the generic address naming no key. Any
/// other fails the test: a write the scan cannot see is a widget it cannot
/// hold to the schema.
const KEYS_ELSEWHERE: &[(&str, KeySource)] = &[
    // The generic command itself.
    ("control_option", KeySource::Caller),
    (
        "set_sync_setting",
        KeySource::Method {
            ty: "SyncSetting",
            method: "key",
        },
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
    let addresses = Addresses::new(constants, dedicated);
    let mut direct: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut calls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    // What a helper taking the tail needs: the prefixes each function
    // names, and the literals each spells.
    let mut prefixes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut literals: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, scanned) in &files {
        let names = addresses.names_of(scanned);
        for f in functions(scanned) {
            if !f.method {
                prefixes
                    .entry(f.name.clone())
                    .or_default()
                    .extend(addresses.prefixes_in(scanned, &f.body, &names));
                literals.entry(f.name.clone()).or_default().extend(
                    string_literals(scanned, f.body.clone())
                        .into_iter()
                        .map(|(_, literal)| literal.to_owned()),
                );
            }
            let mut written = BTreeSet::new();
            let mut named = BTreeSet::new();
            let mut sends_generic = false;
            for addr in addresses.addresses_in(scanned, &f.body, &names) {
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
                    Some(&KeySource::Method { ty, method }) => {
                        let (spelled, unread) = method_keys(&files, ty, method, keys, &key_consts);
                        if unread > 0 {
                            problems.push(format!(
                                "KEYS_ELSEWHERE: {unread} arm(s) of `{ty}::{method}`, where `{}` \
                                 takes its keys, return neither a key literal nor a key constant",
                                f.name
                            ));
                        }
                        if spelled.is_empty() {
                            problems.push(format!(
                                "KEYS_ELSEWHERE: `{ty}::{method}`, where `{}` takes its keys, \
                                 spells no registry key in {STUDIO_COMMANDS}",
                                f.name
                            ));
                        }
                        written.extend(spelled);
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
    // A prefix a callee names, with a tail its caller spells
    // (`diffuse("threshold")` with `fn diffuse(tail: &str)` composing it),
    // and a prefix the function names with a tail a callee returns
    // (`axis_tail(axis)`). A file-level tail table counts (see
    // `dedicated_addresses_named`) but is not followed here: every sender of
    // the file would seem to write every tail. Its sender fails closed.
    for (name, callees) in &calls {
        let spelled: Vec<(usize, &str)> = literals
            .get(name)
            .into_iter()
            .flatten()
            .map(|literal| (0, literal.as_str()))
            .collect();
        let tails: Vec<(usize, &str)> = callees
            .iter()
            .filter_map(|callee| literals.get(callee))
            .flatten()
            .map(|literal| (0, literal.as_str()))
            .collect();
        let pairs = callees
            .iter()
            .filter_map(|callee| prefixes.get(callee))
            .flatten()
            .map(|prefix| (prefix, &spelled))
            .chain(
                prefixes
                    .get(name)
                    .into_iter()
                    .flatten()
                    .map(|prefix| (prefix, &tails)),
            );
        for (prefix, tails) in pairs {
            for address in addresses.composed(prefix, tails) {
                if let Some(key) = dedicated.get(&address) {
                    direct
                        .get_mut(name)
                        .expect("listed")
                        .insert((*key).to_owned());
                }
            }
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

/// The registry keys the method `ty::method` returns, in any `impl ty`
/// block of `files`: each arm of its `match` (or its body) a key literal or
/// a `&str` constant holding one ([`core_writes`]'s `key_consts`). The
/// second value counts the arms it could not read, each a key it may write
/// unseen.
fn method_keys(
    files: &BTreeMap<String, Scanned>,
    ty: &str,
    method: &str,
    keys: &BTreeSet<String>,
    key_consts: &BTreeMap<String, String>,
) -> (BTreeSet<String>, usize) {
    let mut out = BTreeSet::new();
    let mut unread = 0;
    for scanned in files.values() {
        let code = &scanned.code;
        for at in word_positions(code, "impl") {
            let rest = code[at + 4..].trim_start();
            if ident_at(rest, 0) != ty || !rest[ty.len()..].trim_start().starts_with('{') {
                continue;
            }
            let open = at + code[at..].find('{').expect("checked above");
            let block = open..closing_brace(code.as_bytes(), open);
            for f in functions(scanned) {
                if f.name == method && block.contains(&f.body.start) {
                    let body = &code[f.body.clone()];
                    let arms: Vec<usize> = body
                        .match_indices("=>")
                        .map(|(k, _)| f.body.start + k + 2)
                        .collect();
                    let arms = if arms.is_empty() {
                        vec![f.body.start + 1]
                    } else {
                        arms
                    };
                    for start in arms {
                        let end = start + field_end(&code.as_bytes()[start..f.body.end], 0, false);
                        let value = code[start..end].trim().trim_end_matches(',').trim();
                        let literal = string_literals(scanned, start..end)
                            .into_iter()
                            .map(|(_, l)| l)
                            .find(|l| keys.contains(*l));
                        match (literal, key_consts.get(value)) {
                            (Some(literal), _) => {
                                out.insert(literal.to_owned());
                            }
                            (None, Some(key)) => {
                                out.insert(key.clone());
                            }
                            (None, None) => unread += 1,
                        }
                    }
                }
            }
        }
    }
    (out, unread)
}

/// How many places of each UI file write or name each numeric registry
/// option: a reference to a core function that writes it (`module::fn`,
/// called or passed, or the bare name a `use` brought in), or the key
/// itself.
fn ui_writes(
    core: &BTreeMap<String, BTreeSet<String>>,
    numeric: &BTreeSet<String>,
) -> BTreeMap<(String, String), usize> {
    // The command modules (`render`, `binaural`, …) and their parent.
    let modules: BTreeSet<String> = scanned_files(STUDIO_COMMANDS)
        .keys()
        .filter_map(|rel| rel.rsplit_once('/'))
        .map(|(_, file)| file.trim_end_matches(".rs").to_owned())
        .chain(["commands".to_owned()])
        .collect();
    let mut out = BTreeMap::new();
    let ui_files = scanned_files(STUDIO_UI);
    for (rel, scanned) in &ui_files {
        let file = rel
            .strip_prefix(&format!("{STUDIO_UI}/"))
            .expect("under the UI crate")
            .to_owned();
        let code = &scanned.code;
        let uses = use_spans(code);
        let in_use = |at: usize| uses.iter().any(|span| span.contains(&at));
        // The core writers a `use` names, to follow by their bare names.
        let imported: BTreeSet<&str> = uses
            .iter()
            .flat_map(|span| {
                (span.start..span.end)
                    .filter(|&k| {
                        is_ident(code.as_bytes()[k])
                            && (k == 0 || !is_ident(code.as_bytes()[k - 1]))
                    })
                    .map(|k| ident_at(code, k))
            })
            .filter(|name| core.contains_key(*name))
            .collect();
        // `use …::writer as alias;`, and `use …::render::*;` (a command
        // module's glob brings every writer in).
        let mut aliases: BTreeMap<&str, &str> = BTreeMap::new();
        let mut glob = false;
        for span in &uses {
            let text = &code[span.clone()];
            for (k, _) in text.match_indices(" as ") {
                let before = text[..k].trim_end();
                let start = before
                    .bytes()
                    .rposition(|c| !is_ident(c))
                    .map_or(0, |p| p + 1);
                let alias = ident_at(text[k + 4..].trim_start(), 0);
                let original = &before[start..];
                if core.contains_key(original) && !alias.is_empty() {
                    let at = span.start
                        + k
                        + 4
                        + (text[k + 4..].len() - text[k + 4..].trim_start().len());
                    aliases.insert(
                        &code[at..at + alias.len()],
                        &code[span.start + start..span.start + k],
                    );
                }
            }
            for (k, _) in text.match_indices("::*") {
                let before = &text[..k];
                let start = before
                    .bytes()
                    .rposition(|c| !is_ident(c))
                    .map_or(0, |p| p + 1);
                glob |= modules.contains(&before[start..]);
            }
        }
        // Each write where it is seen: (position, key, how many).
        let mut sites: Vec<(usize, String, usize)> = Vec::new();
        for (k, c) in code.char_indices() {
            if !(c.is_ascii_alphabetic() || c == '_') || (k > 0 && is_ident(code.as_bytes()[k - 1]))
            {
                continue;
            }
            let name = ident_at(code, k);
            let qualified = code[..k].ends_with("::");
            let bare = imported.contains(name) || aliases.contains_key(name) || glob;
            if in_use(k) || !(qualified || bare) {
                continue;
            }
            let name = aliases.get(name).copied().unwrap_or(name);
            if let Some(keys) = core.get(name) {
                sites.extend(keys.intersection(numeric).map(|key| (k, key.clone(), 1)));
            }
        }
        sites.extend(literal_site_positions(scanned, numeric));
        for (_, key, n) in follow_helpers(scanned, sites) {
            *out.entry((file.clone(), key)).or_insert(0) += n;
        }
    }
    out
}

/// The writes of a file's helpers that its own code calls, moved to their
/// callers (#1093's review, remark 6): a widget that writes through a
/// helper (`self.set_master_gain(value)`) is a place of its own, as a
/// second widget calling the same helper is another. A helper is a
/// function that builds no widget ([`widget_call`]): it forwards a value
/// its caller's widget chose. A function that draws its widgets itself
/// (`hrtf_rows`, drawn by two views) keeps its writes where they are, each
/// checked against its row once.
///
/// A call whose arguments are all literals (`self.set_master_gain(1.0)`)
/// sets a fixed value, a reset rather than a widget, and is not counted; a
/// helper whose every call is one keeps its writes, counted once where
/// they are. A reference that is not a call (the function passed as a
/// value) counts. A function the file does not call (a panel's `show`,
/// called from elsewhere) keeps its writes. Helpers that call each other in
/// a cycle count as one, at the calls into the cycle from outside it.
fn follow_helpers(
    scanned: &Scanned,
    mut sites: Vec<(usize, String, usize)>,
) -> Vec<(usize, String, usize)> {
    /// Beyond this, call paths multiply past anything a panel holds: a
    /// scan gone wrong, stopped before it fills the memory.
    const SITE_CAP: usize = 100_000;
    let code = &scanned.code;
    let types = impl_types(code);
    struct Helper {
        name: String,
        body: std::ops::Range<usize>,
        callers: Vec<usize>,
    }
    let helpers: Vec<Helper> = functions(scanned)
        .into_iter()
        .filter(|f| widget_call(&code[f.body.clone()]).is_none())
        .map(|f| {
            let callers = references(code, &f.name, f.method, &types)
                .filter(|at| !f.body.contains(at) && !is_definition(code, *at))
                .collect();
            Helper {
                name: f.name,
                body: f.body,
                callers,
            }
        })
        .filter(|h| !h.callers.is_empty())
        .collect();
    // `calls[i]`: the helpers helper `i` calls; `reach[i][j]`: `i` reaches
    // `j` through calls.
    let calls: Vec<Vec<usize>> = helpers
        .iter()
        .map(|h| {
            (0..helpers.len())
                .filter(|&j| helpers[j].callers.iter().any(|at| h.body.contains(at)))
                .collect()
        })
        .collect();
    let reach: Vec<Vec<bool>> = (0..helpers.len())
        .map(|i| {
            let mut seen = vec![false; helpers.len()];
            let mut stack = calls[i].clone();
            while let Some(j) = stack.pop() {
                if !std::mem::replace(&mut seen[j], true) {
                    stack.extend(&calls[j]);
                }
            }
            seen
        })
        .collect();
    // Helpers that call each other in a cycle move as one: their writes go
    // to the calls into the cycle from outside it, never round it.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, reached) in reach.iter().enumerate() {
        if !groups.iter().any(|g| g.contains(&i)) {
            groups.push(
                (0..helpers.len())
                    .filter(|&j| j == i || (reached[j] && reach[j][i]))
                    .collect(),
            );
        }
    }
    // Each group's bodies, and the calls into it: (where, name length).
    type Group = (Vec<std::ops::Range<usize>>, Vec<(usize, usize)>);
    let groups: Vec<Group> = groups
        .into_iter()
        .map(|members| {
            let bodies: Vec<std::ops::Range<usize>> =
                members.iter().map(|&i| helpers[i].body.clone()).collect();
            let callers = members
                .iter()
                .flat_map(|&i| {
                    let helper = &helpers[i];
                    helper.callers.iter().map(|&at| (at, helper.name.len()))
                })
                .filter(|(at, _)| !bodies.iter().any(|b| b.contains(at)))
                .collect();
            (bodies, callers)
        })
        .collect();
    // Callees before callers: one pass per level of calls.
    for _ in 0..=groups.len() {
        let mut moved = false;
        for (bodies, callers) in &groups {
            let within = |at: &usize| bodies.iter().any(|b| b.contains(at));
            let inside: Vec<(usize, String, usize)> = sites
                .iter()
                .filter(|(at, ..)| within(at))
                .cloned()
                .collect();
            let counted: Vec<usize> = callers
                .iter()
                .filter(|&&(at, len)| !literal_call(code, at + len))
                .map(|&(at, _)| at)
                .collect();
            if inside.is_empty() || counted.is_empty() {
                continue;
            }
            sites.retain(|(at, ..)| !within(at));
            let added = inside.len().saturating_mul(counted.len());
            assert!(
                sites.len().saturating_add(added) <= SITE_CAP,
                "following helpers would make {} more write sites: a scan gone wrong",
                added
            );
            for at in counted {
                sites.extend(inside.iter().map(|(_, key, n)| (at, key.clone(), *n)));
            }
            moved = true;
        }
        if !moved {
            break;
        }
    }
    sites
}

/// The types a file implements: the self type of each item-level `impl`
/// block (`Panel` in `impl Panel`, `impl Default for Panel`,
/// `impl<'a> Panel<'a>`), not its trait, its generics, nor an `impl Trait`
/// in a signature.
fn impl_types(code: &str) -> BTreeSet<&str> {
    word_positions(code, "impl")
        .filter(|&at| {
            let before = code[..at].trim_end();
            before.is_empty()
                || before.ends_with(['}', ';', '{', ']'])
                || before.ends_with("unsafe")
        })
        .filter_map(|at| {
            let open = item_end(code.as_bytes(), at)?;
            let mut header = code[at + 4..open].trim_start();
            if header.starts_with('<') {
                let mut depth = 0usize;
                let close = header.char_indices().find_map(|(k, c)| {
                    match c {
                        '<' => depth += 1,
                        '>' if header[..k].ends_with('-') => {}
                        '>' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                return Some(k);
                            }
                        }
                        _ => {}
                    }
                    None
                })?;
                header = &header[close + 1..];
            }
            let header = header.split(" where ").next()?;
            let ty = header
                .rsplit_once(" for ")
                .map_or(header, |(_, ty)| ty)
                .trim_start();
            let name = ident_at(ty, 0);
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

/// Where `name`, a function of this file, is named: `self.name`,
/// `Self::name`, `Type::name` for a type the file implements, or, for a
/// free function, a bare `name`. Not a method or path of something else
/// (`ui.show(…)`, `Group::new`), nor a method's name used bare (a local
/// of the same name).
fn references<'a>(
    code: &'a str,
    name: &'a str,
    method: bool,
    types: &'a BTreeSet<&'a str>,
) -> impl Iterator<Item = usize> + 'a {
    word_positions(code, name).filter(move |&at| {
        let before = &code[..at];
        let own = ["self.", "Self::"].iter().any(|p| {
            before
                .strip_suffix(p)
                .is_some_and(|b| !b.ends_with(|c: char| c == '_' || c.is_ascii_alphanumeric()))
        });
        if own {
            return true;
        }
        if let Some(path) = before.strip_suffix("::") {
            let start = path
                .bytes()
                .rposition(|c| !is_ident(c))
                .map_or(0, |p| p + 1);
            return types.contains(&path[start..]);
        }
        !method && !before.ends_with('.')
    })
}

/// Whether the name at `at` is the one a `fn` declares.
fn is_definition(code: &str, at: usize) -> bool {
    code[..at].trim_end().ends_with("fn")
}

/// Whether the reference ending at `end` is a call whose arguments are all
/// literals (numbers, `true`, `false`): a reset to a fixed value.
fn literal_call(code: &str, end: usize) -> bool {
    let rest = &code[end..];
    if !rest.starts_with('(') {
        return false;
    }
    let mut depth = 0usize;
    let mut close = None;
    for (k, c) in rest.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(k);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else {
        return false;
    };
    let args = &rest[1..close];
    !args.trim().is_empty()
        && args
            .split(',')
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .all(|a| parse_number(a).is_some() || a == "true" || a == "false")
}

/// The `use` statements of a file.
fn use_spans(code: &str) -> Vec<std::ops::Range<usize>> {
    word_positions(code, "use")
        .filter_map(|at| Some(at..statement_end(code.as_bytes(), at)?))
        .collect()
}

/// The writes a file makes of numeric keys spelled as literals, by key:
/// each literal outside a read once, as a key's literal always counted.
/// A key held in a constant (`const KEY: &str = "…";`) counts once at its
/// declaration, as its literal did, or N times where N ≥ 2 writes through
/// the name are seen in its function (a function's constant) or its file
/// (a file-level one): a second widget writing through the constant is
/// seen. The count never falls below the literal's one, so a use this
/// scan misses (another file, a `use … as` alias, a format capture) is a
/// gap the literal rule had too, never a write lost.
fn literal_sites(scanned: &Scanned, numeric: &BTreeSet<String>) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for (_, key, n) in literal_site_positions(scanned, numeric) {
        *out.entry(key).or_insert(0) += n;
    }
    out
}

/// [`literal_sites`], each where it is seen: a constant's writes at its
/// declaration, a literal at itself.
fn literal_site_positions(
    scanned: &Scanned,
    numeric: &BTreeSet<String>,
) -> Vec<(usize, String, usize)> {
    let code = &scanned.code;
    let uses = use_spans(code);
    let written = |at: usize| {
        !uses.iter().any(|statement| statement.contains(&at))
            && !READS.contains(&enclosing_call(code, at))
    };
    let mut out = Vec::new();
    let mut held = Vec::new();
    for KeyConstant {
        name,
        literal,
        decl,
        scope,
    } in key_constants(scanned)
    {
        if !numeric.contains(literal) {
            continue;
        }
        let scope = scope.unwrap_or(0..code.len());
        let writes = word_positions(code, name)
            .filter(|at| scope.contains(at) && !decl.contains(at) && written(*at))
            .count();
        out.push((decl.start, literal.to_owned(), writes.max(1)));
        held.push(decl);
    }
    for (at, literal) in string_literals(scanned, 0..code.len()) {
        if numeric.contains(literal)
            && !held.iter().any(|decl| decl.contains(&at))
            && !READS.contains(&enclosing_call(code, at))
        {
            out.push((at, literal.to_owned(), 1));
        }
    }
    out
}

/// A string constant of a file (`const NAME: &str = "…";`).
struct KeyConstant<'a> {
    name: &'a str,
    literal: &'a str,
    /// The declaration's span.
    decl: std::ops::Range<usize>,
    /// The function body it is named in: `None` at file level or in an
    /// `impl` block, where other files may name it too.
    scope: Option<std::ops::Range<usize>>,
}

/// The string constants of a file.
fn key_constants(scanned: &Scanned) -> Vec<KeyConstant<'_>> {
    let code = &scanned.code;
    let bodies: Vec<std::ops::Range<usize>> =
        functions(scanned).into_iter().map(|f| f.body).collect();
    let mut out = Vec::new();
    for at in word_positions(code, "const") {
        let rest = code[at + 5..].trim_start();
        let name_at = code.len() - rest.len();
        let name = ident_at(code, name_at);
        let after = code[name_at + name.len()..].trim_start();
        if name.is_empty() || name == "fn" || !after.starts_with(':') {
            continue;
        }
        let Some(end) = statement_end(code.as_bytes(), name_at) else {
            continue;
        };
        let ty = &code[name_at + name.len()..end];
        let ty = ty[..ty.find('=').unwrap_or(ty.len())].trim_start_matches(':');
        if ty.split_whitespace().collect::<String>() != "&str"
            && ty.split_whitespace().collect::<String>() != "&'staticstr"
        {
            continue;
        }
        let [(_, literal)] = string_literals(scanned, name_at..end)[..] else {
            continue;
        };
        let scope = bodies
            .iter()
            .filter(|body| body.contains(&at))
            .min_by_key(|body| body.len())
            .cloned();
        out.push(KeyConstant {
            name,
            literal,
            decl: at..end,
            scope,
        });
    }
    out
}

/// A key held in a constant never counts below the one its literal counted:
/// on each way a use escapes the scan (the fixtures below), and on the
/// second write the constant is followed for.
#[test]
fn key_constants_never_count_below_their_literal() {
    let numeric: BTreeSet<String> = ["k_gain", "k_other"].map(str::to_owned).into();
    // The rule before constants were followed: each literal outside a read
    // once.
    let literal_rule = |scanned: &Scanned| -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for (at, literal) in string_literals(scanned, 0..scanned.code.len()) {
            if numeric.contains(literal) && !READS.contains(&enclosing_call(&scanned.code, at)) {
                *out.entry(literal.to_owned()).or_insert(0) += 1;
            }
        }
        out
    };
    // Each escape: (what, its files).
    let escapes: &[(&str, &[&str])] = &[
        (
            "written from another file",
            &[
                r#"pub const KEY: &str = "k_gain";"#,
                r#"fn draw(&mut self) { self.set_option(super::KEY, 1); self.set_option(super::KEY, 2); }"#,
            ],
        ),
        (
            "written through a `use … as` alias",
            &[r#"pub const KEY: &str = "k_gain";
fn shown(&self) -> bool { self.host.read().option_f64(KEY).is_some() }
fn draw(&mut self) { use self::KEY as K; self.set_option(K, 1); self.set_option(K, 2); }"#],
        ),
        (
            "written through a format capture",
            &[r#"fn draw(&mut self) {
    const KEY: &str = "k_gain";
    self.set_option(&format!("{KEY}"), 1);
}"#],
        ),
        (
            "written through a re-export defined in another file",
            &[
                r#"pub use foo::GAIN as GAIN_KEY;"#,
                r#"pub const GAIN: &str = "k_gain";
fn shown(&self) -> bool { self.host.read().declares_option(GAIN) }"#,
                r#"use super::GAIN_KEY;
fn draw(&mut self) { self.set_option(GAIN_KEY, 1); }"#,
            ],
        ),
        (
            "used in another constant's initializer",
            &[r#"const KEY_A: &str = "k_gain";
const FLAG: bool = true;
const ALIAS: &str = if FLAG { KEY_A } else { "k_other" };
fn shown(&self) -> bool { self.host.read().option_f64(KEY_A).is_some() }
fn draw(&mut self) { self.set_option(ALIAS, 1); }"#],
        ),
        (
            "captured with a space (`{KEY }`)",
            &[r#"fn draw(&mut self) {
    const KEY: &str = "k_gain";
    let _ = self.host.read().option_f64(KEY);
    self.send_raw(&format!("{KEY }"));
}"#],
        ),
        (
            "written after a `+ use<>` bound",
            &[r#"pub const GAIN: &str = "k_gain";
fn shown(&self) -> bool { self.host.read().declares_option(GAIN) }
fn label() -> impl Fn() + use<> { || {} }
fn draw(&mut self) { self.set_option(GAIN, 1); }
const LIMIT: u32 = 3;"#],
        ),
    ];
    let mut problems = Vec::new();
    for (what, files) in escapes {
        for source in *files {
            let scanned = scan(source);
            let (now, before) = (literal_sites(&scanned, &numeric), literal_rule(&scanned));
            for (key, n) in &before {
                let counted = now.get(key).copied().unwrap_or(0);
                if counted < *n {
                    problems.push(format!(
                        "a key constant {what}: `{key}` counts {counted}, its literal {n}"
                    ));
                }
            }
        }
    }

    // The case constants are followed for: a second widget writing through
    // the same constant counts twice, where its literal counted once.
    let count = |source: &str| {
        literal_sites(&scan(source), &numeric)
            .get("k_gain")
            .copied()
            .unwrap_or(0)
    };
    let second_write = r#"fn lfe_block(&mut self, ui: &mut Ui) {
    const KEY: &str = "k_gain";
    if !self.host.read().declares_option(KEY) { return; }
    if changed { self.set_option(KEY, serde_json::json!(db)); }
    if reset { self.set_option(KEY, serde_json::json!(10.0)); }
}"#;
    if count(second_write) != 2 {
        problems.push(format!(
            "two writes through a function's constant count {}, not 2",
            count(second_write)
        ));
    }
    let file_level = r#"const KEY: &str = "k_gain";
fn a(&mut self) { self.set_option(KEY, 1); }
fn b(&mut self) { self.set_option(KEY, 2); }"#;
    if count(file_level) != 2 {
        problems.push(format!(
            "two writes through a file-level constant count {}, not 2",
            count(file_level)
        ));
    }
    // And one write, the Studio's case today, counts once.
    let one_write = r#"fn lfe_block(&mut self, ui: &mut Ui) {
    const KEY: &str = "k_gain";
    let db = self.host.read().option_f64(KEY);
    if changed { self.set_option(KEY, serde_json::json!(db)); }
}"#;
    if count(one_write) != 1 {
        problems.push(format!(
            "one write through a constant counts {}, not 1",
            count(one_write)
        ));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The calls that read an option by its key: a key passed to one is no
/// write.
const READS: &[&str] = &[
    "declares_option",
    "option_f64",
    "option_i64",
    "option_u64",
    "option_bool",
    "option_str",
    "get",
    "supports_realtime",
];

/// The name of the call whose parentheses hold `at`, if any.
fn enclosing_call(code: &str, at: usize) -> &str {
    let bytes = code.as_bytes();
    let mut depth = 0usize;
    for k in (0..at).rev() {
        match bytes[k] {
            b')' | b']' | b'}' => depth += 1,
            b'[' | b'{' if depth == 0 => return "",
            b'(' if depth == 0 => {
                let name_end = code[..k].trim_end().len();
                let start = bytes[..name_end]
                    .iter()
                    .rposition(|&c| !is_ident(c))
                    .map_or(0, |p| p + 1);
                return &code[start..name_end];
            }
            b'(' | b'[' | b'{' => depth -= 1,
            b';' if depth == 0 => return "",
            _ => {}
        }
    }
    ""
}

/// The `(file, key)` pairs written from more than one place, and from how
/// many: the test fails when another place appears, a widget it would not
/// see.
const UI_SITES: &[(&str, &str, usize)] = &[
    // A switch that sets or clears it, then the channel count's field.
    ("panels/audio_input.rs", "live_input_carrier_channels", 2),
];

/// The `floor` the one call of [`GRID_FN`] naming `sender` passes, as a
/// number: the argument at the place of [`GRID_FLOOR`] among the function's
/// parameters. Fails unless `fn grid_field` is one, holds [`GRID_FIELD`],
/// holds one range, `.range(floor..=…)`, before it, and uses `floor` only
/// as the test knows (that range, `unwrap_or(floor)`, `max(floor)`): a
/// widget that stopped taking its caller's floor would otherwise pass on
/// the caller's literal.
fn grid_floor(scanned: &Scanned, path: &str, key: &str, sender: &str) -> Result<f64, String> {
    let code = &scanned.code;
    // The arguments (or parameters) of the call (or declaration) whose
    // parenthesis opens at `open`. `generics` also nests `<…>` (a
    // declaration's types, never a call's comparisons). A comma this does
    // not nest (a closure's parameters) makes one argument too many, which
    // the count below refuses.
    let args = |open: usize, generics: bool| -> Vec<&str> {
        let bytes = code.as_bytes();
        let close = closing_paren(bytes, open);
        let mut parts = Vec::new();
        let (mut depth, mut start) = (0usize, open + 1);
        for k in open + 1..close {
            match bytes[k] {
                b'(' | b'[' | b'{' => depth += 1,
                b'<' if generics => depth += 1,
                b'>' if generics && bytes[k - 1] != b'-' => depth = depth.saturating_sub(1),
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    parts.push(code[start..k].trim());
                    start = k + 1;
                }
                _ => {}
            }
        }
        parts.push(code[start..close].trim());
        parts.retain(|part| !part.is_empty());
        parts
    };
    // A parameter's name: `mut floor: u32` → `floor`, `&mut self` → `self`.
    let name_of = |param: &str| -> String {
        let pattern = param.split(':').next().unwrap_or("").trim();
        let pattern = pattern.trim_start_matches('&').trim_start();
        let pattern = if pattern.starts_with('\'') {
            pattern.split_once(' ').map_or(pattern, |(_, rest)| rest)
        } else {
            pattern
        };
        let pattern = pattern.strip_prefix("mut ").unwrap_or(pattern).trim();
        ident_at(pattern, 0).to_owned()
    };
    let mut declared = Vec::new();
    let mut calls = Vec::new();
    for at in word_positions(code, GRID_FN) {
        let after = code[at + GRID_FN.len()..].trim_start();
        if !after.starts_with('(') {
            continue;
        }
        let open = code.len() - after.len();
        if code[..at].trim_end().ends_with("fn") {
            let params: Vec<String> = args(open, true)
                .iter()
                .map(|param| name_of(param))
                .filter(|name| name != "self")
                .collect();
            declared.push(params);
        } else if args(open, false).last().is_some_and(|last| *last == sender) {
            calls.push(args(open, false));
        }
    }
    let [params] = &declared[..] else {
        return Err(format!(
            "{path}: {} `fn {GRID_FN}`, not one",
            declared.len()
        ));
    };
    let place = params
        .iter()
        .position(|name| name == GRID_FLOOR)
        .ok_or_else(|| format!("{path}: `{GRID_FN}` has no `{GRID_FLOOR}` parameter"))?;
    let [call] = &calls[..] else {
        return Err(format!(
            "{path}: `{key}`: {} calls of `{GRID_FN}` send through `{sender}`, not one",
            calls.len()
        ));
    };
    if call.len() != params.len() {
        return Err(format!(
            "{path}: `{key}`: a call of `{GRID_FN}` passes {} arguments where it takes {}: \
             the floor's place is not known",
            call.len(),
            params.len()
        ));
    }

    // The widget still bounds its range by the floor it is given.
    let function = functions(scanned)
        .into_iter()
        .find(|f| f.name == GRID_FN)
        .ok_or_else(|| format!("{path}: no body for `fn {GRID_FN}`"))?;
    let anchor = code[function.body.clone()]
        .find(GRID_FIELD)
        .map(|k| function.body.start + k)
        .ok_or_else(|| format!("{path}: `fn {GRID_FN}` no longer holds {GRID_FIELD:?}"))?;
    let ranges: Vec<usize> = code[function.body.clone()]
        .match_indices("..=")
        .map(|(k, _)| function.body.start + k)
        .collect();
    let widget_range = match ranges[..] {
        [op] => code[..op]
            .trim_end()
            .ends_with(&format!(".range({GRID_FLOOR}")),
        _ => false,
    };
    if ranges.len() != 1 {
        return Err(format!(
            "{path}: `fn {GRID_FN}` holds {} `..=` ranges, the test knows one, the \
             widget's `.range({GRID_FLOOR}..=…)`: another may be the one its upper \
             bound is read from",
            ranges.len()
        ));
    }
    if !widget_range {
        return Err(format!(
            "{path}: `fn {GRID_FN}`'s range is not `.range({GRID_FLOOR}..=…)`: its \
             widget may not take its caller's floor"
        ));
    }
    let from = function.body.start.max(anchor.saturating_sub(WIDGET_REACH));
    match last_range(code, from, anchor) {
        Some([(lo, _), _]) if lo == GRID_FLOOR => {}
        _ => {
            return Err(format!(
                "{path}: `fn {GRID_FN}`'s range before {GRID_FIELD:?} is not \
                 `{GRID_FLOOR}..=…`: its widget may not take its caller's floor"
            ));
        }
    }
    let body = &code[function.body.clone()];
    for k in word_positions(body, GRID_FLOOR) {
        // `max(floor)` or `unwrap_or(floor)` as a method or a whole name,
        // not `set_max(floor)`.
        let called = |name: &str| {
            body[..k]
                .strip_suffix(&format!("{name}("))
                .is_some_and(|before| {
                    before.ends_with('.') || before.bytes().last().is_none_or(|c| !is_ident(c))
                })
        };
        let known =
            body[k + GRID_FLOOR.len()..].starts_with("..=") || called("unwrap_or") || called("max");
        if !known {
            return Err(format!(
                "{path}: `fn {GRID_FN}` uses `{GRID_FLOOR}` otherwise than as its range's \
                 low bound, `unwrap_or({GRID_FLOOR})` or `max({GRID_FLOOR})`: check that \
                 the widget still takes its caller's floor, then teach this test"
            ));
        }
    }

    let floor = call[place];
    parse_number(floor).ok_or_else(|| {
        format!(
            "{path}: `{key}`'s floor `{floor}` is not a literal: write the schema's \
             minimum, or make the row `unchecked` and say why"
        )
    })
}

/// The closing parenthesis of the one at `open`.
fn closing_paren(code: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (k, &b) in code.iter().enumerate().skip(open) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return k;
                }
            }
            _ => {}
        }
    }
    code.len()
}

/// The variant a `pair` row's anchor names: `Self::Variant` in
/// `Self::Variant => (`.
fn pair_variant(anchor: &str) -> Result<&str, String> {
    anchor
        .strip_suffix(" => (")
        .filter(|variant| variant.starts_with("Self::"))
        .ok_or_else(|| format!("the anchor {anchor:?} is not `Self::Variant => (`"))
}

/// That `variant`'s arm of the method `key_method` in `core` (the file of a
/// `pair` row's range) spells `key`, and no other arm names the variant: a
/// widget handed one variant's range writes that variant's key.
fn pair_key_matches(
    core: &Scanned,
    anchor: &str,
    key_method: &str,
    key: &str,
) -> Result<(), String> {
    let variant = pair_variant(anchor)?;
    let methods: Vec<Function> = functions(core)
        .into_iter()
        .filter(|f| f.name == key_method)
        .collect();
    let [method] = &methods[..] else {
        return Err(format!(
            "{} functions named `{key_method}`, not one: the key of {variant} is not found",
            methods.len()
        ));
    };
    let body = &core.code[method.body.clone()];
    // A plain match: every arm one `Type::Variant` and a bare string, so
    // no or-pattern, guard, catch-all, nested match or computed key can
    // send the variant elsewhere.
    let mut spelled = None;
    let mut arms = 0;
    for (k, _) in body.match_indices("=>") {
        let pattern = body[..k]
            .rsplit([',', '{', '}'])
            .next()
            .unwrap_or_default()
            .trim();
        let arm = body[k + 2..].trim_start();
        // The scan blanks a literal's text: read it from the source.
        let open = method.body.start + body.len() - arm.len();
        let literal = arm
            .strip_prefix('"')
            .and_then(|a| a.split_once('"'))
            .filter(|(_, rest)| rest.trim_start().starts_with([',', '}']))
            .map(|(blank, _)| &core.text[open + 1..open + 1 + blank.len()])
            .filter(|text| !text.contains('\\'));
        let plain = pattern.split_once("::").is_some_and(|(ty, name)| {
            !ty.is_empty()
                && ty.bytes().all(is_ident)
                && !name.is_empty()
                && name.bytes().all(is_ident)
        });
        let (true, Some(text)) = (plain, literal) else {
            return Err(format!(
                "`{key_method}` has an arm `{pattern} => …` that is not one variant and a \
                 string key: keep it a plain match"
            ));
        };
        arms += 1;
        if pattern.rsplit("::").next() == Some(variant.rsplit("::").next().unwrap_or(variant))
            && spelled.replace(text).is_some()
        {
            return Err(format!("`{key_method}` has two arms for {variant}"));
        }
    }
    if arms == 0 {
        return Err(format!("`{key_method}` is not a match of its variants"));
    }
    if spelled != Some(key) {
        return Err(format!(
            "`{key_method}` gives {variant} the key {spelled:?}, not {key:?}: the widget \
             handed {variant}'s range writes another option"
        ));
    }
    Ok(())
}

/// That the widget takes the range a `pair` row's core hands it unchanged:
/// the first of `uses` (`let (min, max) = ...;`) binds it, the last (the
/// widget's `.range(min..=max)`) follows within the same braces, and
/// nothing in between names either bound (a `let max = max.min(100.0);`
/// would narrow it).
fn pair_range_reaches_widget(ui: &Scanned, uses: &[&str]) -> Result<(), String> {
    let (Some(first), Some(last)) = (uses.first(), uses.last()) else {
        return Err("no `uses`".to_owned());
    };
    let names: Vec<&str> = first
        .strip_prefix("let (")
        .and_then(|rest| rest.split_once(')'))
        .map(|(names, _)| names.split(',').map(str::trim).collect())
        .filter(|names: &Vec<&str>| names.len() == 2 && names.iter().all(|n| !n.is_empty()))
        .ok_or_else(|| format!("the first of `uses`, {first:?}, does not bind `let (lo, hi)`"))?;
    let starts: Vec<usize> = ui.code.match_indices(first).map(|(at, _)| at).collect();
    let [start] = starts[..] else {
        return Err(format!("{first:?} occurs {} times, not once", starts.len()));
    };
    let from = start + first.len();
    let code = ui.code.as_bytes();
    let mut depth = 0usize;
    let mut end = None;
    for (k, &c) in code.iter().enumerate().skip(from) {
        if ui.code[k..].starts_with(last) {
            end = Some(k);
            break;
        }
        match c {
            b'{' => depth += 1,
            b'}' if depth == 0 => break,
            b'}' => depth -= 1,
            _ => {}
        }
    }
    let end = end.ok_or_else(|| {
        format!("{last:?} does not follow {first:?} within its braces: the widget may take another range")
    })?;
    // The rest of the braces the range is bound in: a second `.range(…)`,
    // on the widget or a later statement, would replace it.
    let taken = end + last.len();
    let mut depth = 0usize;
    let close = code[from..]
        .iter()
        .position(|&c| match c {
            b'{' => {
                depth += 1;
                false
            }
            b'}' if depth == 0 => true,
            b'}' => {
                depth -= 1;
                false
            }
            _ => false,
        })
        .map_or(code.len(), |k| from + k);
    if ui.code[taken..close.max(taken)].contains(".range(") {
        return Err(format!(
            "a second `.range(…)` follows {last:?} where the range is bound: the range the \
             core hands the widget may be replaced"
        ));
    }
    let between = &ui.code[from..end];
    if let Some(name) = names
        .iter()
        .find(|name| word_positions(between, name).next().is_some())
    {
        return Err(format!(
            "`{name}` is named between {first:?} and {last:?}: the range may not reach \
             the widget as the core hands it"
        ));
    }
    Ok(())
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
        Bounds::Grid { sender } => {
            let path = format!("{STUDIO_UI}/{}", row.file);
            let scanned = files
                .get(&path)
                .ok_or_else(|| format!("UI_ROWS names {path}, which does not exist"))?;
            let floor = grid_floor(scanned, &path, row.key, sender)?;
            let upper = UiRow {
                bounds: Bounds::Upper {
                    anchor: GRID_FIELD,
                    unit: Unit::Same,
                },
                ..*row
            };
            let (_, hi) = read_bounds(&upper, files)?;
            return Ok((Some(floor), hi));
        }
        Bounds::Pair {
            file,
            anchor,
            key_method,
            uses,
        } => {
            if uses.is_empty() || !file.starts_with("core/src/host/") {
                return Err(format!(
                    "UI_ROWS: the `pair` row of `{}` must name how the widget takes its \
                     range (`uses`) and a file of the core's commands (core/src/host/)",
                    row.key
                ));
            }
            let ui = format!("{STUDIO_UI}/{}", row.file);
            let empty = scan("");
            let ui_scanned = files.get(&ui).unwrap_or(&empty);
            if let Some(missing) = uses.iter().find(|text| !ui_scanned.text.contains(**text)) {
                return Err(format!(
                    "{ui}: `{}`'s widget no longer spells {missing:?}: it may not take \
                     the range {file} hands it",
                    row.key
                ));
            }
            pair_range_reaches_widget(ui_scanned, uses)
                .map_err(|e| format!("{ui}: `{}`'s widget: {e}", row.key))?;
            let path = repo_root().join("omniphony-studio-egui").join(file);
            let source = std::fs::read_to_string(&path)
                .map_err(|e| format!("reading {}: {e}", path.display()))?;
            let scanned = scan(&source);
            pair_key_matches(&scanned, anchor, key_method, row.key)
                .map_err(|e| format!("{file}: {e}"))?;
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
    if let Unit::Scaled(conversion) = unit {
        scale_factor(conversion).map_err(|e| format!("UI_ROWS, `{}`: {e}", row.key))?;
        let body = &scanned.code[function.body.clone()];
        scaled_once(body, conversion).map_err(|e| {
            format!(
                "{path}: `{}`'s widget, in `{}`: {e}: the widget may scale it otherwise",
                row.key, function.name
            )
        })?;
    }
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
    let op = from
        + scanned.code[from..at]
            .rfind("..=")
            .expect("last_range found one");
    if let Some(other) = widget_call(&scanned.code[op..at]) {
        return Err(format!(
            "{path}: the last range before {anchor:?} belongs to another widget (a \
             `{other}` lies between): `{}`'s own range is not written `a..=b`; \
             write the schema's bounds, or make the row `unchecked` and say why",
            row.key
        ));
    }
    let hi = hi.ok_or_else(|| not_literal(&hi_text))?;
    let lo = match (lo, upper_only) {
        (_, true) => None,
        (Some(lo), false) => Some(unit.to_option(lo)),
        (None, false) => return Err(not_literal(&lo_text)),
    };
    Ok((lo, unit.to_option(hi)))
}

/// That `body` (a widget's function) scales the conversion's value once,
/// and so: `conversion` is written once, as the whole value its statement
/// sends (a call's last argument) or stores (an assignment's right side),
/// with nothing around it but brackets, an `as f32`/`as f64` cast or an
/// `f32::from`/`f64::from` (`radius_cm / 100.0 / 10.0` and
/// `(percent / 100.0) as f32 * 0.5` are refused); and the value it scales
/// (`radius_cm`) is not otherwise scaled in the function
/// (`let shown = radius_cm / 100.0;` beside a send of
/// `radius_cm as f64 / 1000.0`).
fn scaled_once(body: &str, conversion: &str) -> Result<(), String> {
    let hits: Vec<usize> = word_positions(body, conversion).collect();
    let [at] = hits[..] else {
        return Err(format!(
            "the conversion {conversion:?} is written {} times, not once",
            hits.len()
        ));
    };
    let sent = sent_value(body, at).map(strip_value_wrappers);
    if sent != Some(conversion) {
        return Err(format!(
            "the conversion {conversion:?} is not the whole value its statement writes \
             ({:?})",
            sent.unwrap_or("not a call's last argument or an assignment")
        ));
    }
    let value = conversion
        .split([' ', '/', '*'])
        .next()
        .filter(|v| !v.is_empty() && v.bytes().all(is_ident))
        .ok_or_else(|| format!("the conversion {conversion:?} does not scale a name"))?;
    // A factor: `*` or `/`. An offset (`100.0 - percent`, a shown
    // complement) leaves the scale alone.
    let factor = ['/', '*'];
    let other = word_positions(body, value).filter(|&k| k != at).find(|&k| {
        // Past a cast or the brackets closing around the value.
        let mut after = body[k + value.len()..].trim_start();
        loop {
            if let Some(rest) = after.strip_prefix(')') {
                after = rest.trim_start();
            } else if let Some(rest) = after.strip_prefix("as ") {
                let ty = ident_at(rest.trim_start(), 0);
                after = rest.trim_start()[ty.len()..].trim_start();
            } else {
                break;
            }
        }
        // Before: a binary operator, not a dereference (`*radius_cm`).
        let before = body[..k].trim_end().trim_end_matches(['(', ' ']);
        let binary = before
            .strip_suffix(factor)
            .map(str::trim_end)
            .is_some_and(|b| {
                b.ends_with(|c: char| c == '_' || c == ')' || c.is_ascii_alphanumeric())
            });
        after.starts_with(factor) || binary
    });
    if let Some(k) = other {
        let end = body[k..].find([';', ',']).map_or(body.len(), |e| k + e);
        return Err(format!(
            "`{value}` is scaled again, `{}`, besides {conversion:?}",
            body[k..end].trim()
        ));
    }
    Ok(())
}

/// The value the statement holding `at` writes: the right side of its
/// assignment (`*blend = value;`, `let w = value;`), or else the last
/// argument of the call it is (`control_x(&self.host, value);`). `None` for
/// a compound assignment (`*blend *= value;`) or any other statement.
fn sent_value(body: &str, at: usize) -> Option<&str> {
    let start = body[..at].rfind([';', '{', '}']).map_or(0, |k| k + 1);
    let end = at + body[at..].find(';')?;
    let statement = body[start..end].trim();
    // A `=` outside brackets that is not part of `==`, `!=`, `<=`, `>=` or
    // `=>`: the assignment, whose right side is the whole value.
    let bytes = statement.as_bytes();
    let mut depth = 0usize;
    for (k, &c) in bytes.iter().enumerate() {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let prev = k.checked_sub(1).map(|p| bytes[p]);
                let next = bytes.get(k + 1).copied();
                if matches!(prev, Some(b'=' | b'!' | b'<' | b'>'))
                    || matches!(next, Some(b'=' | b'>'))
                {
                    continue;
                }
                if matches!(
                    prev,
                    Some(b'*' | b'/' | b'+' | b'-' | b'%' | b'&' | b'|' | b'^')
                ) {
                    return None;
                }
                return Some(statement[k + 1..].trim());
            }
            _ => {}
        }
    }
    let inner = statement.strip_suffix(')')?;
    // The call's own `(`: the one its closing bracket matches.
    let mut depth = 0usize;
    let open = inner.char_indices().rev().find_map(|(k, c)| {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' if depth == 0 => return Some(k),
            '(' | '[' | '{' => depth = depth.saturating_sub(1),
            _ => {}
        }
        None
    })?;
    // A trailing comma, as rustfmt leaves after a wrapped last argument.
    let args = inner[open + 1..].trim_end();
    let args = args.strip_suffix(',').unwrap_or(args);
    let mut depth = 0usize;
    let last = args
        .char_indices()
        .filter(|&(_, c)| {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            c == ',' && depth == 0
        })
        .last()
        .map_or(0, |(k, _)| k + 1);
    Some(args[last..].trim())
}

/// A value without the wrappers that keep its scale: brackets,
/// `as f32`/`as f64`, `f32::from(…)`/`f64::from(…)`.
fn strip_value_wrappers(mut value: &str) -> &str {
    loop {
        let before = value;
        value = value.trim();
        for cast in [" as f32", " as f64"] {
            value = value.strip_suffix(cast).unwrap_or(value);
        }
        for from in ["f32::from(", "f64::from(", "("] {
            if let Some(inner) = value.strip_prefix(from).and_then(|v| v.strip_suffix(')'))
                && balanced(inner)
            {
                value = inner;
            }
        }
        if value == before {
            return value;
        }
    }
}

/// Whether every bracket in `text` closes, in order.
fn balanced(text: &str) -> bool {
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            _ => {}
        }
    }
    depth == 0
}

/// The factor a [`Unit::Scaled`] conversion applies: `x / 100.0` is 0.01,
/// `x * 1000.0` is 1000, and a chain multiplies its steps
/// (`x / 10.0 / 100.0` is 0.001). Anything but a name followed by `/ n` or
/// `* n` steps, each a literal, is refused.
fn scale_factor(conversion: &str) -> Result<f64, String> {
    let not_simple = || {
        format!("the conversion {conversion:?} is not `value / n` or `value * n`, chained or not")
    };
    let mut words = conversion.split(' ');
    let value = words.next().unwrap_or_default();
    if value.is_empty()
        || value.starts_with(|c: char| c.is_ascii_digit())
        || !value.bytes().all(is_ident)
    {
        return Err(not_simple());
    }
    let mut factor = None;
    while let Some(op) = words.next() {
        let divide = match op {
            "/" => true,
            "*" => false,
            _ => return Err(not_simple()),
        };
        let n = words
            .next()
            .and_then(parse_number)
            .filter(|n| *n != 0.0 && n.is_finite())
            .ok_or_else(|| format!("the conversion {conversion:?} does not scale by a literal"))?;
        let so_far = factor.unwrap_or(1.0);
        factor = Some(if divide { so_far / n } else { so_far * n });
    }
    match factor {
        None => Err(not_simple()),
        Some(f) if f != 0.0 && f.is_finite() => Ok(f),
        Some(_) => Err(format!(
            "the conversion {conversion:?} scales by zero or an infinity"
        )),
    }
}

/// Whether two bounds are the same. Two whole numbers (counts, indices,
/// `i32::MAX`) compare exactly: one off is another limit. The schema's whole
/// bounds come from integer kinds, or from `f32`s small enough to hold them
/// exactly. Any other pair compares as `f32`s, or within a relative 1e-6:
/// the schema publishes some fractional bounds as `f32`, and a scaled widget
/// bound (kHz × 1000) can land an ulp off the whole number it means.
fn same(a: f64, b: f64) -> bool {
    if a.fract() == 0.0 && b.fract() == 0.0 {
        return a == b;
    }
    (a as f32) == (b as f32) || (a - b).abs() <= 1e-6 * a.abs().max(b.abs())
}

/// A `pair` row holds the variant's key with its range, and the widget to
/// the range as the core hands it (#1093's review, remark 8): swapped keys,
/// a narrowed bound, a range taken in another scope each fail.
#[test]
fn pair_rows_bind_the_key_and_the_widget_to_the_range() {
    const CORE: &str = r#"
impl SyncSetting {
    pub fn key(self) -> &'static str {
        match self {
            Self::LoopBandwidthHz => "loop_bandwidth_hz",
            Self::RealignThresholdMs => "realign_threshold_ms",
        }
    }
    pub fn range(self) -> (f64, f64) {
        match self {
            Self::LoopBandwidthHz => (0.0, 1.0),
            Self::RealignThresholdMs => (1.0, 1000.0),
        }
    }
}"#;
    const UI: &str = r#"
fn rows(&mut self, ui: &mut Ui) {
    for setting in ROWS {
        let (min, max) = setting.range();
        let mut value = setting.get(&self.host);
        row(ui, |ui| {
            ui.add(egui::DragValue::new(&mut value).range(min..=max));
        });
    }
}"#;
    let bandwidth = ("Self::LoopBandwidthHz => (", "loop_bandwidth_hz");
    let realign = ("Self::RealignThresholdMs => (", "realign_threshold_ms");
    let key_ok = |core: &str, (anchor, key): (&str, &str)| {
        pair_key_matches(&scan(core), anchor, SYNC_KEY, key)
    };
    let widget_ok = |ui: &str| pair_range_reaches_widget(&scan(ui), SYNC_WIDGET);

    for row in [bandwidth, realign] {
        assert_eq!(key_ok(CORE, row), Ok(()), "{row:?}");
    }
    assert_eq!(widget_ok(UI), Ok(()));

    // The two keys swapped: each variant's range reaches the other option.
    let swapped = CORE
        .replace("=> \"loop_bandwidth_hz\"", "=> \"TMP\"")
        .replace("=> \"realign_threshold_ms\"", "=> \"loop_bandwidth_hz\"")
        .replace("=> \"TMP\"", "=> \"realign_threshold_ms\"");
    for row in [bandwidth, realign] {
        assert!(key_ok(&swapped, row).is_err(), "{row:?} with swapped keys");
    }
    // A variant with no arm, or two.
    let missing = CORE.replace(
        "            Self::RealignThresholdMs => \"realign_threshold_ms\",\n",
        "",
    );
    assert!(key_ok(&missing, realign).is_err());
    let twice = CORE.replace(
        "            Self::RealignThresholdMs => \"realign_threshold_ms\",",
        "            Self::RealignThresholdMs => \"realign_threshold_ms\",\n            Self::RealignThresholdMs => \"loop_bandwidth_hz\",",
    );
    assert!(key_ok(&twice, realign).is_err());

    // An arm shared with another variant, or guarded: not this variant's
    // alone.
    let shared = CORE.replace(
        "            Self::RealignThresholdMs => \"realign_threshold_ms\",",
        "            Self::RealignThresholdMs | Self::Other => \"realign_threshold_ms\",",
    );
    assert!(key_ok(&shared, realign).is_err(), "an or-pattern");
    let second_in_pattern = CORE.replace(
        "            Self::RealignThresholdMs => \"realign_threshold_ms\",",
        "            Self::Other | Self::RealignThresholdMs => \"realign_threshold_ms\",",
    );
    assert!(
        key_ok(&second_in_pattern, realign).is_err(),
        "second in an or-pattern"
    );
    let caught_first = CORE.replace(
        "            Self::LoopBandwidthHz => \"loop_bandwidth_hz\",",
        "            _ if late => \"loop_bandwidth_hz\",\n            Self::LoopBandwidthHz => \"loop_bandwidth_hz\",",
    );
    assert!(
        key_ok(&caught_first, realign).is_err(),
        "a guarded catch-all first"
    );
    // A computed key, a binding catch-all, a nested match: not a plain
    // match.
    for arm in [
        "Self::RealignThresholdMs => if legacy { \"realign_threshold_ms\" } else { \"loop_bandwidth_hz\" },",
        "Self::RealignThresholdMs => REALIGN,",
        "Self::RealignThresholdMs => \"realign_threshold_ms\".replace(\"realign_threshold_ms\", \"loop_bandwidth_hz\"),",
        "Self::RealignThresholdMs => \"realign_threshold_ms\",\n            other => \"loop_bandwidth_hz\",",
        "Self::RealignThresholdMs => match late { _ => \"realign_threshold_ms\" },",
    ] {
        let core = CORE.replace("Self::RealignThresholdMs => \"realign_threshold_ms\",", arm);
        assert!(key_ok(&core, realign).is_err(), "{arm}");
    }
    let guarded = CORE.replace(
        "            Self::RealignThresholdMs => \"realign_threshold_ms\",",
        "            Self::RealignThresholdMs if late => \"loop_bandwidth_hz\",\n            _ => \"realign_threshold_ms\",",
    );
    assert!(key_ok(&guarded, realign).is_err(), "a guard");

    // A bound narrowed between the range and the widget.
    let narrowed = UI.replace(
        "let (min, max) = setting.range();",
        "let (min, max) = setting.range();\n        let max = max.min(100.0);",
    );
    assert!(widget_ok(&narrowed).is_err(), "narrowed upper bound");
    let lowered = UI.replace(
        "let mut value = setting.get(&self.host);",
        "let mut value = setting.get(&self.host).max(min);",
    );
    assert!(widget_ok(&lowered).is_err(), "a bound named in between");
    // A second range on the widget, which replaces the first.
    let replaced = UI.replace(".range(min..=max)", ".range(min..=max).range(0.0..=100.0)");
    assert!(widget_ok(&replaced).is_err(), "a second `.range`");
    let restated = UI.replace(
        "        row(ui, |ui| {",
        "        let drag = egui::DragValue::new(&mut value).range(min..=max);\n        let drag = drag.range(0.0..=100.0);\n        row(ui, |ui| {",
    );
    assert!(
        widget_ok(&restated).is_err(),
        "re-ranged in a later statement"
    );
    // The widget's range outside the braces the range is bound in: the
    // `min` and `max` it takes are the function's, not the setting's.
    let elsewhere = UI
        .replace(
            "fn rows(&mut self, ui: &mut Ui)",
            "fn rows(&mut self, ui: &mut Ui, min: f64, max: f64)",
        )
        .replace(".range(min..=max)", ".range(0.0..=1.0)")
        .replace(
            "    }\n}",
            "    }\n    ui.add(egui::DragValue::new(&mut 0.0).range(min..=max));\n}",
        );
    assert_eq!(elsewhere.matches(".range(min..=max)").count(), 1);
    assert!(
        widget_ok(&elsewhere).is_err(),
        "range taken in another scope"
    );
}

/// A scaled row is read with the factor its widget's function applies, and
/// fails when that function converts otherwise (#1093's review, remark 7:
/// a divisor of 1000 for 100, a multiplier of 100 for 1000).
#[test]
fn scaled_rows_read_the_conversion_their_widget_applies() {
    assert_eq!(scale_factor("radius_cm / 100.0"), Ok(0.01));
    assert_eq!(scale_factor("cutoff_khz * 1000.0"), Ok(1000.0));
    assert!(scale_factor("radius_cm").is_err());
    assert!(scale_factor("radius_cm / scale").is_err());
    assert!(scale_factor("radius_cm / 0.0").is_err());
    // A chain is read whole (#1105's review, remark 4): `/ 10.0 / 100.0`
    // is 0.001, not the last step's 0.01.
    let chain = scale_factor("radius_cm / 10.0 / 100.0").unwrap();
    assert!(same(chain, 0.001), "{chain}");
    assert_eq!(scale_factor("cutoff_khz * 10.0 * 100.0"), Ok(1000.0));
    assert_eq!(scale_factor("percent * 10.0 / 1000.0"), Ok(0.01));
    for refused in [
        "radius_cm / 10.0 + 1.0",
        "radius_cm / 10.0 /",
        "10.0 / radius_cm",
        "(radius_cm / 10.0) / 100.0",
        "100.0 * 10.0",
        "100 * 10.0",
        "radius_cm.round() / 100.0",
    ] {
        assert!(scale_factor(refused).is_err(), "{refused}");
    }
    // Refused for the shape, not read as a bad step.
    for shape in ["radius_cm as f64 / 100.0", "radius_cm  / 100.0"] {
        let e = scale_factor(shape).unwrap_err();
        assert!(e.contains("is not `value / n`"), "{shape}: {e}");
    }
    // The product is checked, not only each step.
    for out_of_range in ["x * f64::MAX * 10.0", "x * 1e-200 * 1e-200"] {
        let e = scale_factor(out_of_range).unwrap_err();
        assert!(e.contains("zero or an infinity"), "{out_of_range}: {e}");
    }

    const UI: &str = r#"
fn draw(&mut self, ui: &mut Ui) {
    let mut radius_cm = (self.radius * 100.0) as f32;
    if slider(ui, &mut radius_cm, 5.0..=15.0) {
        cmd::control_radius(&self.host, radius_cm / 100.0);
    }
}
fn other(&mut self) {
    let x = radius_cm / 100.0;
}"#;
    let read = |ui: &str, conversion: &'static str| {
        let files: BTreeMap<String, Scanned> =
            [(format!("{STUDIO_UI}/panels/fixture.rs"), scan(ui))].into();
        let row = widget_in(
            "panels/fixture.rs",
            "radius_m",
            "cmd::control_radius(",
            Unit::Scaled(conversion),
        );
        read_bounds(&row, &files)
    };
    let (lo, hi) = read(UI, "radius_cm / 100.0").unwrap();
    assert!(same(lo.unwrap(), 0.05) && same(hi, 0.15), "{lo:?} {hi}");
    // The widget's function divides by 1000: the row's conversion is gone.
    let thousand = UI.replace(
        "cmd::control_radius(&self.host, radius_cm / 100.0)",
        "cmd::control_radius(&self.host, radius_cm / 1000.0)",
    );
    assert!(read(&thousand, "radius_cm / 100.0").is_err());
    // Multiplied where the row divides.
    let multiplied = UI.replace(
        "cmd::control_radius(&self.host, radius_cm / 100.0)",
        "cmd::control_radius(&self.host, radius_cm * 100.0)",
    );
    assert!(read(&multiplied, "radius_cm / 100.0").is_err());
    // Converted twice in the widget's function: which one is sent is not
    // read.
    let twice = UI.replace(
        "    if slider(",
        "    let shown = radius_cm / 100.0;\n    if slider(",
    );
    assert!(read(&twice, "radius_cm / 100.0").is_err());
    // Chained after the conversion: 0.001, read as 0.01.
    let chained = UI.replace(
        "cmd::control_radius(&self.host, radius_cm / 100.0)",
        "cmd::control_radius(&self.host, radius_cm / 100.0 / 10.0)",
    );
    assert!(read(&chained, "radius_cm / 100.0").is_err(), "chained");
    // The row names the whole chain: read at 0.001.
    let (lo, hi) = read(&chained, "radius_cm / 100.0 / 10.0").unwrap();
    assert!(same(lo.unwrap(), 0.005) && same(hi, 0.015), "{lo:?} {hi}");
    for sent in [
        "(radius_cm / 100.0) / 10.0",
        "2.0 * (radius_cm / 100.0)",
        "((radius_cm / 100.0)) * 0.1",
    ] {
        let bracketed = UI.replace(
            "cmd::control_radius(&self.host, radius_cm / 100.0)",
            &format!("cmd::control_radius(&self.host, {sent})"),
        );
        assert!(read(&bracketed, "radius_cm / 100.0").is_err(), "{sent}");
    }
    // Brackets alone, or a cast, change nothing.
    let cast = UI.replace(
        "cmd::control_radius(&self.host, radius_cm / 100.0)",
        "cmd::control_radius(&self.host, f64::from((radius_cm / 100.0) as f32))",
    );
    assert!(read(&cast, "radius_cm / 100.0").is_ok(), "a cast");
    // Anything else around the conversion: a factor after a cast or a
    // call, an offset.
    for sent in [
        "(radius_cm / 100.0) as f64 * 0.5",
        "f64::from(radius_cm / 100.0) * 2.0",
        "1.0 - f64::from(radius_cm / 100.0)",
        "f64::from(radius_cm / 100.0).max(0.1)",
    ] {
        let wrapped = UI.replace(
            "cmd::control_radius(&self.host, radius_cm / 100.0)",
            &format!("cmd::control_radius(&self.host, {sent})"),
        );
        assert!(read(&wrapped, "radius_cm / 100.0").is_err(), "{sent}");
    }
    // Stored rather than sent: the whole right side.
    let stored = UI.replace(
        "cmd::control_radius(&self.host, radius_cm / 100.0);",
        "*radius = f64::from(radius_cm / 100.0);\n        cmd::control_radius(&self.host, *radius);",
    );
    assert!(read(&stored, "radius_cm / 100.0").is_ok(), "stored");
    // Stored with anything else around it, or compounded.
    for store in [
        "*radius = 0.5 * f64::from(radius_cm / 100.0);",
        "*radius = 1.0 - f64::from(radius_cm / 100.0);",
        "*radius *= f64::from(radius_cm / 100.0);",
        "let m = 2.0 * (radius_cm / 100.0);",
    ] {
        let wrong = UI.replace(
            "cmd::control_radius(&self.host, radius_cm / 100.0);",
            &format!("{store}\n        cmd::control_radius(&self.host, *radius);"),
        );
        assert!(read(&wrong, "radius_cm / 100.0").is_err(), "{store}");
    }
    // rustfmt's wrapped call, with its trailing comma.
    let wrapped = UI.replace(
        "cmd::control_radius(&self.host, radius_cm / 100.0);",
        "cmd::control_radius(\n            &self.host,\n            radius_cm / 100.0,\n        );",
    );
    assert!(
        read(&wrapped, "radius_cm / 100.0").is_ok(),
        "a wrapped call"
    );
    // Scaled elsewhere past a cast or a call; not by a method or an offset.
    for elsewhere in [
        "radius_cm as f64 / 1000.0",
        "f64::from(radius_cm) / 1000.0",
        "(radius_cm) * 0.1",
    ] {
        let other = UI.replace(
            "    if slider(",
            &format!("    let shown = {elsewhere};\n    if slider("),
        );
        assert!(read(&other, "radius_cm / 100.0").is_err(), "{elsewhere}");
    }
    for harmless in ["radius_cm.round()", "100.0 - radius_cm", "*radius_cm"] {
        let other = UI.replace(
            "    if slider(",
            &format!("    let shown = {harmless};\n    if slider("),
        );
        assert!(read(&other, "radius_cm / 100.0").is_ok(), "{harmless}");
    }
    // A factor before the value elsewhere.
    let factor = UI.replace(
        "    if slider(",
        "    let shown = 0.01 * radius_cm;\n    if slider(",
    );
    assert!(
        read(&factor, "radius_cm / 100.0").is_err(),
        "a factor before the value"
    );
    // The conversion shown, another sent.
    let shown = UI
        .replace(
            "    if slider(",
            "    let shown = radius_cm / 100.0;\n    if slider(",
        )
        .replace(
            "cmd::control_radius(&self.host, radius_cm / 100.0)",
            "cmd::control_radius(&self.host, radius_cm / 1000.0)",
        );
    assert!(
        read(&shown, "radius_cm / 100.0").is_err(),
        "shown one way, sent another"
    );
}

/// A write through a helper counts at each widget that calls it, not once
/// in the helper (#1093's review, remark 6); a call with literal arguments
/// is a reset, and a function that draws its own widget keeps its write.
#[test]
fn writes_through_a_helper_count_at_its_callers() {
    // Sites as `follow_helpers` takes them: each `WRITE` marks a write of
    // `k_gain` where it stands.
    let count = |source: &str| -> usize {
        let scanned = scan(source);
        let sites = scanned
            .code
            .match_indices("WRITE")
            .map(|(at, _)| (at, "k_gain".to_owned(), 1))
            .collect();
        follow_helpers(&scanned, sites)
            .iter()
            .map(|(.., n)| n)
            .sum()
    };
    const ONE: &str = r#"
impl Panel {
    fn show(&mut self, ui: &mut Ui) {
        let response = ui.add(egui::Slider::new(&mut value, 0.0..=2.0));
        if response.double_clicked() {
            self.set_gain(1.0);
        } else if response.changed() {
            self.set_gain(value);
        }
    }
    fn set_gain(&mut self, gain: f32) {
        WRITE(&self.host, gain);
    }
}"#;
    assert_eq!(count(ONE), 1, "one widget and a reset");
    // A second widget through the same helper.
    let second = ONE.replace(
        "            self.set_gain(value);\n",
        "            self.set_gain(value);\n        }\n        if ui.add(egui::Slider::new(&mut fine, 0.0..=8.0)).changed() {\n            self.set_gain(fine);\n",
    );
    assert_eq!(count(&second), 2, "a second widget");
    // Through a chain of helpers, or a free function, or `Self::`.
    let chained = ONE
        .replace("self.set_gain(value);", "self.apply(value);")
        .replace(
            "    fn set_gain(",
            "    fn apply(&mut self, v: f32) {\n        self.set_gain(v);\n    }\n    fn set_gain(",
        );
    assert_eq!(count(&chained), 1, "a chain of helpers");
    let chained_twice = chained.replace(
        "self.apply(value);",
        "self.apply(value);\n            Self::apply(self, value);",
    );
    assert_eq!(count(&chained_twice), 2, "called twice through a chain");
    let free = r#"
fn show(ui: &mut Ui, host: &Host) {
    if ui.add(egui::Slider::new(&mut a, 0.0..=2.0)).changed() { set_gain(host, a); }
    if ui.add(egui::Slider::new(&mut b, 0.0..=8.0)).changed() { set_gain(host, b); }
}
fn set_gain(host: &Host, gain: f32) { WRITE(host, gain); }"#;
    assert_eq!(count(free), 2, "a free helper");
    // Passed as a value: a place the scan cannot see the widget of.
    let passed = ONE.replace("self.set_gain(value);", "row(ui, Self::set_gain);");
    assert_eq!(count(&passed), 1);
    let passed_twice = ONE.replace(
        "self.set_gain(value);",
        "row(ui, Self::set_gain);\n            row(ui, Self::set_gain);",
    );
    assert_eq!(count(&passed_twice), 2, "passed as a value twice");
    // Another receiver's method of the same name is not a call of it.
    let other = ONE.replace(
        "self.set_gain(value);",
        "self.set_gain(value);\n            ui.set_gain(value);",
    );
    assert_eq!(count(&other), 1, "another receiver's `set_gain`");
    // A function that draws its widget, drawn by two views: one widget.
    const DRAWS: &str = r#"
impl Panel {
    pub fn tab(&mut self, ui: &mut Ui) { self.rows(ui); }
    pub fn essentials(&mut self, ui: &mut Ui) { self.rows(ui); }
    fn rows(&mut self, ui: &mut Ui) {
        if ui.add(egui::Slider::new(&mut value, 0.0..=2.0)).changed() {
            WRITE(&self.host, value);
        }
    }
}"#;
    assert_eq!(count(DRAWS), 1, "a widget drawn by two views");
    // Helpers calling each other in a cycle keep their writes, however
    // often they call each other: no site multiplies.
    let looped = r#"
fn a(x: f32) { b(x); b(x); WRITE(x); }
fn b(x: f32) { a(x); a(x); }
fn show(ui: &mut Ui) { if ui.add(egui::Slider::new(&mut v, 0.0..=1.0)).changed() { a(v); } }"#;
    assert_eq!(count(looped), 1, "a cycle of helpers");
    let looped_twice = looped.replace(
        " { a(v); } }",
        " { a(v); } if ui.add(egui::Slider::new(&mut w, 0.0..=1.0)).changed() { b(w); } }",
    );
    assert_eq!(count(&looped_twice), 2, "a cycle entered by two widgets");
    // Only the implemented type's path is a call: not a trait's.
    let traits = ONE
        .replace("impl Panel {", "impl Default for Panel {")
        .replace(
            "self.set_gain(value);",
            "self.set_gain(value);\n            Default::set_gain(value);",
        );
    assert_eq!(count(&traits), 1, "a trait's path");
    // Called through the type's path.
    let typed = ONE.replace(
        "self.set_gain(value);",
        "self.set_gain(value);\n            Panel::set_gain(self, value);",
    );
    assert_eq!(count(&typed), 2, "`Panel::set_gain(self, …)`");
    let generic = typed.replace("impl Panel {", "impl<F: Fn() -> R> Panel<F> {");
    assert_eq!(count(&generic), 2, "a generic impl with an arrow");
    let other_self = ONE.replace(
        "self.set_gain(value);",
        "self.set_gain(value);\n            MySelf::set_gain(value);",
    );
    assert_eq!(count(&other_self), 1, "`MySelf::` is not `Self::`");
    // A local of a method helper's name is not a call of it.
    let local = ONE.replace(
        "self.set_gain(value);",
        "self.set_gain(value);\n            let set_gain = value;\n            take(set_gain);",
    );
    assert_eq!(count(&local), 1, "a local named like the method");
    // A helper that checks a range is still a helper.
    let checks = second.replace(
        "        WRITE(&self.host, gain);",
        "        if (0.0..=2.0).contains(&gain) {\n            WRITE(&self.host, gain);\n        }",
    );
    assert_eq!(count(&checks), 2, "a helper with a `..=` of its own");
    // Only resets call it: its write stays, once.
    let resets = ONE.replace("self.set_gain(value);", "self.set_gain(0.5);");
    assert_eq!(count(&resets), 1, "resets only");
}

#[test]
fn whole_bounds_compare_exactly_and_fractional_ones_through_f32() {
    assert!(!same(I32_MAX, I32_MAX - 1.0));
    assert!(!same(1.0, 2.0));
    assert!(!same(0.0, 1.0));
    // 16.1 kHz scaled to Hz is 16100.000000000002.
    assert!(same(16100.0, 16.1 * 1000.0));
    // Apart as f32s, within a relative 1e-6.
    assert!(same(0.5, 0.500_000_25));
    assert!(same(f64::from(0.999_f32), 0.999));
    assert!(same(f64::from(0.1_f32), 0.1));
    assert!(!same(0.999, 0.998));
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
    let sites = ui_writes(&core, &numeric);
    let found: BTreeSet<(String, String)> = sites.keys().cloned().collect();
    let expected_sites: BTreeMap<(String, String), usize> = UI_SITES
        .iter()
        .map(|(file, key, n)| (((*file).to_owned(), (*key).to_owned()), *n))
        .collect();
    for ((file, key), n) in &sites {
        let expected = expected_sites
            .get(&(file.clone(), key.clone()))
            .copied()
            .unwrap_or(1);
        if *n != expected {
            problems.push(format!(
                "{STUDIO_UI}/{file} writes `{key}` from {n} places, UI_SITES expects \
                 {expected}: a place beyond the row's is a widget (or a reset) whose range \
                 this test does not check. Prefer one place; another is an exception \
                 (UI_SITES, counted as extra-ui-site), which only shrinks"
            ));
        }
    }
    for (file, key) in expected_sites.keys() {
        if !found.contains(&(file.clone(), key.clone())) {
            problems.push(format!(
                "UI_SITES lists `{key}` in {file}, which no longer writes it"
            ));
        }
    }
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
    let files = scanned_files(STUDIO_UI);
    for (file, key) in listed.difference(&found) {
        let row = UI_ROWS
            .iter()
            .find(|row| row.file == file && row.key == key)
            .expect("listed");
        let text = files
            .get(&format!("{STUDIO_UI}/{file}"))
            .map_or("", |scanned| scanned.text.as_str());
        // The anchor still there: the widget is, and the scan lost it.
        let still = match row.bounds {
            Bounds::Widget { anchor, .. } | Bounds::Upper { anchor, .. } => text.contains(anchor),
            Bounds::Grid { sender } => text.contains(sender),
            Bounds::Pair { uses, .. } => uses.iter().all(|u| text.contains(*u)),
            Bounds::Unchecked(_) => false,
        };
        problems.push(if still {
            format!(
                "{STUDIO_UI}/{file}: the scan no longer sees `{key}` written, yet the row's \
                 anchor is still there: teach tests/option_registry_ratchets.rs how the \
                 widget now writes (do not remove the row)"
            )
        } else {
            format!(
                "UI_ROWS lists `{key}` in {STUDIO_UI}/{file}, which no longer writes it: \
                 remove the row"
            )
        });
    }

    let mut seen = BTreeSet::new();
    for row in UI_ROWS {
        if !seen.insert((row.file, row.key)) {
            problems.push(format!("UI_ROWS lists `{}` in {} twice", row.key, row.file));
        }
    }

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

    let known: BTreeMap<(String, String), [f64; 4]> = KNOWN_DRIFT
        .iter()
        .map(|(file, key, range)| (((*file).to_owned(), (*key).to_owned()), *range))
        .collect();
    if known.len() != KNOWN_DRIFT.len() {
        problems.push("KNOWN_DRIFT lists an entry twice".to_owned());
    }
    for (file, key) in known.keys() {
        if !listed.contains(&(file.clone(), key.clone())) {
            problems.push(format!(
                "KNOWN_DRIFT lists `{key}` in {file}, which UI_ROWS does not: a drift is \
                 recorded against a row; it goes when the widget takes the schema's range"
            ));
        }
    }
    if expected_sites.len() != UI_SITES.len() {
        problems.push("UI_SITES lists an entry twice".to_owned());
    }
    for ((file, key), [lo, hi, min, max]) in &drift {
        match known.get(&(file.clone(), key.clone())) {
            Some(recorded)
                if recorded
                    .iter()
                    .zip([lo, hi, min, max])
                    .all(|(a, b)| same(*a, *b)) => {}
            Some([klo, khi, kmin, kmax]) => problems.push(format!(
                "{STUDIO_UI}/{file}: `{key}` spans {}..={} against the schema's {}..={}; \
                 KNOWN_DRIFT records {}..={} against {}..={}: give the widget the \
                 schema's range, or, where the schema's side moved, decide which side \
                 is right before recording it",
                bound(*lo),
                bound(*hi),
                bound(*min),
                bound(*max),
                bound(*klo),
                bound(*khi),
                bound(*kmin),
                bound(*kmax)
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
