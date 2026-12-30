//! The name an object is shown by.

use std::sync::Arc;

/// The bytes kept in place: `Obj_` and any id take 14, a channel label less.
const SHORT: usize = 22;

/// The name of an object, or a channel's label. It goes with the object into
/// each list it is shown in, from one payload to the next: a copy of it takes
/// no memory of its own, however long the name, so that lists whose objects
/// change places, or that are shorter than the last, cost none either. The
/// text of a long one goes with the last list that has it.
#[derive(Clone)]
pub enum ObjectName {
    /// As the constructors make it: valid UTF-8, up to the length.
    Short([u8; SHORT], u8),
    Long(Arc<str>),
}

impl ObjectName {
    /// The name of an object that has not been given one.
    pub fn of_id(id: u32) -> Self {
        use std::io::Write;
        let mut text = [0; SHORT];
        let mut rest = &mut text[..];
        // (It has the room, and then does not fail.)
        _ = write!(rest, "Obj_{id}");
        let len = SHORT - rest.len();
        Self::Short(text, len as u8)
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Short(text, len) => {
                let text = text.get(..usize::from(*len)).unwrap_or_default();
                std::str::from_utf8(text).unwrap_or_default()
            }
            Self::Long(text) => text,
        }
    }
}

impl Default for ObjectName {
    fn default() -> Self {
        Self::Short([0; SHORT], 0)
    }
}

impl From<&str> for ObjectName {
    fn from(name: &str) -> Self {
        let mut text = [0; SHORT];
        match text.get_mut(..name.len()) {
            Some(place) => {
                place.copy_from_slice(name.as_bytes());
                Self::Short(text, name.len() as u8)
            }
            None => Self::Long(name.into()),
        }
    }
}

impl From<String> for ObjectName {
    fn from(name: String) -> Self {
        name.as_str().into()
    }
}

impl From<&ObjectName> for ObjectName {
    fn from(name: &ObjectName) -> Self {
        name.clone()
    }
}

impl std::ops::Deref for ObjectName {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for ObjectName {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            // The usual case: a copy of the same one.
            (Self::Long(one), Self::Long(other)) if Arc::ptr_eq(one, other) => true,
            _ => self.as_str() == other.as_str(),
        }
    }
}

impl PartialEq<str> for ObjectName {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for ObjectName {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl std::fmt::Display for ObjectName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

impl std::fmt::Debug for ObjectName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_the_text_it_was_given_whatever_its_length() {
        for text in ["", "L", "Scène", &"é".repeat(11), &"é".repeat(12)] {
            let name = ObjectName::from(text);
            assert_eq!(name, text);
            assert_eq!(name, name.clone());
            assert_eq!(name, ObjectName::from(text.to_string()));
            assert_ne!(name, ObjectName::from(format!("{text}.")));
        }
        for id in [0, 7, u32::MAX] {
            assert_eq!(ObjectName::of_id(id), format!("Obj_{id}").as_str());
        }
    }

    /// A long one is not copied.
    #[test]
    fn a_copy_is_the_same_text_in_memory() {
        let name = ObjectName::from("n".repeat(5000));
        assert_eq!(name.as_str().as_ptr(), name.clone().as_str().as_ptr());
    }
}
