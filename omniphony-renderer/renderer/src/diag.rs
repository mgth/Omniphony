//! What a diagnostic (a log line, a refusal broadcast to clients) may quote
//! of a name or a path a client chose, and how long the line may be.
//!
//! A profile name is chosen by a client and kept whole for lookup and
//! persistence, and paths are built from it (a correction filter's directory,
//! a layout file). Quoted whole, one long name makes every line that mentions
//! it as long, a refusal too long for a datagram among them. So a diagnostic
//! quotes a name through [`name`], a path through [`path`], and a line that
//! may still carry a long cause is bounded through [`line`].

use std::borrow::Cow;
use std::path::Path;

/// Most bytes of a name, or of one path component, a diagnostic quotes, the
/// `…` marking a cut included.
pub const NAME_MAX: usize = 64;
/// Most bytes of a diagnostic line, the `…` included.
pub const LINE_MAX: usize = 1024;

const CUT: &str = "…";

/// `text` if it fits in `max` bytes, else its start cut on a character and
/// marked with `…`, `max` bytes at most in all.
pub fn bounded(text: &str, max: usize) -> Cow<'_, str> {
    debug_assert!(max >= CUT.len(), "a bound shorter than its marker");
    if text.len() <= max {
        return text.into();
    }
    let mut end = max.saturating_sub(CUT.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CUT}", &text[..end]).into()
}

/// A name as a diagnostic quotes it: [`NAME_MAX`] bytes at most.
pub fn name(text: &str) -> Cow<'_, str> {
    bounded(text, NAME_MAX)
}

/// A path as a diagnostic quotes it: every component longer than
/// [`NAME_MAX`] bytes shortened as a [`name`], the others as they are.
pub fn path(path: &Path) -> String {
    let shown = path.display().to_string();
    if path.components().all(|c| c.as_os_str().len() <= NAME_MAX) {
        return shown;
    }
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        let text = component.as_os_str().to_string_lossy();
        out.push(name(&text).as_ref());
    }
    out.display().to_string()
}

/// A diagnostic line bounded to [`LINE_MAX`] bytes. A longer one loses its
/// middle, not its end: a cause opens with what it is about and ends with
/// the reason (`File name too long (os error 36)`), which is what a person
/// needs.
pub fn line(text: String) -> String {
    if text.len() <= LINE_MAX {
        return text;
    }
    let room = LINE_MAX - CUT.len();
    let mut head = room / 2;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - (room - head);
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{CUT}{}", &text[..head], &text[tail..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_cut_on_a_character_with_its_marker_inside_the_bound() {
        assert_eq!(name("short"), "short");
        let long = "é".repeat(100);
        let shown = name(&long);
        assert!(shown.len() <= NAME_MAX, "{}", shown.len());
        assert!(shown.ends_with('…'));
        let exact = "n".repeat(NAME_MAX);
        assert_eq!(name(&exact), exact);
        assert_eq!(name(&"n".repeat(NAME_MAX + 1)).len(), NAME_MAX);
    }

    #[test]
    fn a_path_shortens_its_long_components_only() {
        let long = "n".repeat(300);
        let shown = path(&Path::new("/cfg/room-correction").join(&long).join("a.wav"));
        // Compared by component: the separator is the platform's.
        let components = Path::new(&shown);
        assert!(components.starts_with("/cfg/room-correction"), "{shown}");
        assert!(components.ends_with("a.wav"), "{shown}");
        assert_eq!(components.components().count(), 5, "{shown}");
        assert!(!shown.contains(&"n".repeat(NAME_MAX)), "{shown}");
        assert_eq!(path(Path::new("/cfg/a/b.yaml")), "/cfg/a/b.yaml");
    }

    #[test]
    fn a_line_keeps_its_start_and_its_reason() {
        let text = format!("refused: cannot create /x/{}: é too long", "n".repeat(3000));
        let shown = line(text);
        assert!(shown.len() <= LINE_MAX);
        assert!(shown.starts_with("refused: cannot create /x/"));
        assert!(shown.ends_with("é too long"), "{shown}");
        assert_eq!(line("short".into()), "short");
    }
}
