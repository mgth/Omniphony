//! A state message that is one plain value for one field of the model: the
//! rows of the parser's table that name what they write, with no event of
//! their own and no arm in the dispatcher.

use std::fmt;

use super::dispatch::Change;
use crate::model::live::Live;

/// The value a message carried, where it goes, and what that changes for the
/// UI whatever the value.
#[derive(Clone)]
pub struct Leaf {
    pub(super) address: &'static str,
    pub(super) change: Change,
    pub(super) write: Write,
}

/// A value read from a message, with what puts it in the model.
#[derive(Clone)]
pub(super) enum Write {
    Number(f64, fn(&mut Live, f64)),
    Flag(bool, fn(&mut Live, bool)),
    Count(u32, fn(&mut Live, u32)),
    Text(String, fn(&mut Live, String)),
}

impl Leaf {
    pub(super) fn apply(self, live: &mut Live) -> Change {
        match self.write {
            Write::Number(value, set) => set(live, value),
            Write::Flag(value, set) => set(live, value),
            Write::Count(value, set) => set(live, value),
            Write::Text(value, set) => set(live, value),
        }
        self.change
    }
}

/// The address says where the value goes: a function pointer prints as a
/// number that changes from one run to the next.
impl fmt::Debug for Leaf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value: &dyn fmt::Debug = match &self.write {
            Write::Number(value, _) => value,
            Write::Flag(value, _) => value,
            Write::Count(value, _) => value,
            Write::Text(value, _) => value,
        };
        write!(f, "Leaf({}: {value:?}, {:?})", self.address, self.change)
    }
}

/// A blank text is none.
pub(super) fn non_empty(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

/// `0` means "unset" for the evaluation-grid sizes (`tauri-bridge.js`).
pub(super) fn positive(value: u32) -> Option<u32> {
    (value > 0).then_some(value)
}

/// The document a text holds; none when it cannot be read.
pub(super) fn json<T: serde::de::DeserializeOwned>(text: String) -> Option<T> {
    serde_json::from_str(&text).ok()
}
