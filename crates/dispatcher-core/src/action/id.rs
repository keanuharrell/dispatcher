//! [`ActionId`]: the validated, dotted name of an action.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The id of an action, such as `request.send`.
///
/// An id is two or more dot-separated segments. Each segment starts with a
/// lowercase ASCII letter and continues with lowercase letters, digits or
/// underscores: `[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+`. The first segment is
/// the namespace (`request`, `workspace`, ...).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ActionId(String);

/// Returned when a string is not a valid [`ActionId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid action id {0:?}: expected dotted lowercase segments like \"request.send\" \
     ([a-z][a-z0-9_]* separated by '.', at least two segments)"
)]
pub struct InvalidActionId(pub String);

impl ActionId {
    /// Validates `id` and wraps it.
    pub fn new(id: impl Into<String>) -> Result<Self, InvalidActionId> {
        let id = id.into();
        if is_valid(&id) {
            Ok(Self(id))
        } else {
            Err(InvalidActionId(id))
        }
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The namespace, i.e. the first segment (`request` for `request.send`).
    pub fn namespace(&self) -> &str {
        self.0.split('.').next().unwrap_or(&self.0)
    }
}

fn is_valid(id: &str) -> bool {
    let mut segments = 0usize;
    for segment in id.split('.') {
        segments += 1;
        let mut chars = segment.chars();
        match chars.next() {
            Some(c) if c.is_ascii_lowercase() => {}
            _ => return false,
        }
        if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
            return false;
        }
    }
    segments >= 2
}

impl fmt::Display for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ActionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for ActionId {
    type Err = InvalidActionId;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for ActionId {
    type Error = InvalidActionId;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl TryFrom<&str> for ActionId {
    type Error = InvalidActionId;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl From<ActionId> for String {
    fn from(id: ActionId) -> Self {
        id.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_ids() {
        for id in [
            "request.send",
            "workspace.open",
            "a.b.c",
            "test.add_2",
            "x1.y_z",
        ] {
            assert!(ActionId::new(id).is_ok(), "{id}");
        }
        assert_eq!(
            ActionId::new("request.send").unwrap().namespace(),
            "request"
        );
    }

    #[test]
    fn rejects_invalid_ids() {
        for id in [
            "",
            "request",
            "Request.send",
            "request.",
            ".send",
            "request..send",
            "1a.b",
            "a._b",
            "a.b-c",
            "a.b c",
            "a.B",
        ] {
            assert!(ActionId::new(id).is_err(), "{id:?}");
        }
    }

    #[test]
    fn serde_validates() {
        let id: ActionId = serde_json::from_str("\"test.echo\"").unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"test.echo\"");
        assert!(serde_json::from_str::<ActionId>("\"nope\"").is_err());
    }
}
