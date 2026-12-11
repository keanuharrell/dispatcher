//! Request ids: paths relative to `requests/`, without the `.toml` extension.

use std::borrow::Cow;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::RequestIdError;

/// File name reserved for folder metadata; it can never be a request.
pub const FOLDER_FILE: &str = "folder.toml";

/// Stable id of a request: its path relative to `requests/`, with `/`
/// separators and no extension, such as `users/create-user`.
///
/// Every segment is non-empty, matches `[A-Za-z0-9._-]+`, and doesn't start
/// with `.`. The last segment can't be `folder` (`folder.toml` is reserved).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(String);

impl RequestId {
    /// Validates `id` and wraps it.
    pub fn new(id: impl Into<String>) -> Result<Self, RequestIdError> {
        let id = id.into();
        validate(&id)?;
        Ok(Self(id))
    }

    /// The id as a string, such as `users/create-user`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path segments.
    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// The last segment (the file stem).
    pub fn file_stem(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// The folder part, such as `users` for `users/create-user`; `None` at the top level.
    pub fn folder(&self) -> Option<&str> {
        self.0.rsplit_once('/').map(|(folder, _)| folder)
    }

    /// Path of the file relative to `requests/`, such as `users/create-user.toml`.
    pub fn to_path(&self) -> PathBuf {
        let mut path: PathBuf = self.segments().collect();
        path.set_extension("toml");
        path
    }

    /// Path of the file relative to the workspace root, such as
    /// `requests/users/create-user.toml`.
    pub fn to_workspace_path(&self) -> PathBuf {
        Path::new(crate::workspace::REQUESTS_DIR).join(self.to_path())
    }

    /// Builds an id from a path relative to `requests/`. The path must end in
    /// `.toml` and must not be `folder.toml`.
    pub fn from_path(path: &Path) -> Result<Self, RequestIdError> {
        let err = |reason| RequestIdError {
            id: path.display().to_string(),
            reason,
        };
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            return Err(err("request files must have the .toml extension"));
        }
        let mut segments = Vec::new();
        let stem = path.with_extension("");
        for component in stem.components() {
            match component {
                Component::Normal(s) => segments.push(s.to_str().ok_or_else(|| err("not UTF-8"))?),
                _ => return Err(err("must be a plain relative path")),
            }
        }
        Self::new(segments.join("/"))
    }

    /// Turns a display name into a valid single-segment slug: lowercase ASCII
    /// letters and digits, with runs of anything else collapsed to `-`.
    /// Returns `request` if nothing usable is left.
    pub fn slugify(name: &str) -> String {
        let mut slug = String::with_capacity(name.len());
        for c in name.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
            } else if !slug.ends_with('-') && !slug.is_empty() {
                slug.push('-');
            }
        }
        while slug.ends_with('-') {
            slug.pop();
        }
        match slug.as_str() {
            "" => "request".to_owned(),
            "folder" => "request-folder".to_owned(),
            _ => slug,
        }
    }
}

fn validate(id: &str) -> Result<(), RequestIdError> {
    let err = |reason| {
        Err(RequestIdError {
            id: id.to_owned(),
            reason,
        })
    };
    if id.is_empty() {
        return err("must not be empty");
    }
    for segment in id.split('/') {
        if let Err(reason) = validate_segment(segment) {
            return err(reason);
        }
    }
    if id.rsplit('/').next() == Some("folder") {
        return err("'folder' is reserved for folder.toml");
    }
    Ok(())
}

/// Checks one path segment (also used for environment keys): non-empty,
/// `[A-Za-z0-9._-]+`, not starting with `.` (so never `..`).
pub(crate) fn validate_segment(segment: &str) -> Result<(), &'static str> {
    if segment.is_empty() {
        return Err("segments must not be empty");
    }
    if segment.starts_with('.') {
        return Err("segments must not start with '.'");
    }
    if !segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("segments may only contain A-Z, a-z, 0-9, '.', '_' and '-'");
    }
    Ok(())
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RequestId({:?})", self.0)
    }
}

impl FromStr for RequestId {
    type Err = RequestIdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl AsRef<str> for RequestId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Serialize for RequestId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RequestId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(s).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for RequestId {
    fn schema_name() -> Cow<'static, str> {
        "RequestId".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "Request id: the file path relative to requests/ without .toml, with '/' separators, e.g. \"users/create-user\".",
            "pattern": "^[A-Za-z0-9_-][A-Za-z0-9._-]*(/[A-Za-z0-9_-][A-Za-z0-9._-]*)*$",
            "examples": ["health", "users/create-user"]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_ids() {
        for id in ["health", "users/create-user", "a.b/c_d/E-9", "v1.2"] {
            assert!(RequestId::new(id).is_ok(), "{id}");
        }
    }

    #[test]
    fn invalid_ids() {
        for id in [
            "",
            "/a",
            "a/",
            "a//b",
            "../a",
            "a/..",
            ".hidden",
            "a/.b",
            "with space",
            "a\\b",
            "ünï",
            "folder",
            "users/folder",
        ] {
            assert!(RequestId::new(id).is_err(), "{id:?}");
        }
    }

    #[test]
    fn path_round_trip() {
        let id = RequestId::new("users/create-user").unwrap();
        assert_eq!(id.to_path(), Path::new("users").join("create-user.toml"));
        assert_eq!(RequestId::from_path(&id.to_path()).unwrap(), id);
        assert_eq!(id.folder(), Some("users"));
        assert_eq!(id.file_stem(), "create-user");
        assert!(RequestId::from_path(Path::new("users/folder.toml")).is_err());
        assert!(RequestId::from_path(Path::new("users/x.json")).is_err());
        assert!(RequestId::from_path(Path::new("../x.toml")).is_err());
    }

    #[test]
    fn slugify() {
        assert_eq!(RequestId::slugify("Create user"), "create-user");
        assert_eq!(RequestId::slugify("  GET /users?id=1 "), "get-users-id-1");
        assert_eq!(RequestId::slugify("Ünïcode!!"), "n-code");
        assert_eq!(RequestId::slugify("***"), "request");
        assert_eq!(RequestId::slugify("Folder"), "request-folder");
        for name in ["Create user", "***", "Folder", "a.b", "--x--"] {
            let slug = RequestId::slugify(name);
            assert!(RequestId::new(&slug).is_ok(), "{name} -> {slug}");
        }
    }
}
