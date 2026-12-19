//! The workspace on disk: a directory meant for git, with `notes.toml`
//! (its id and name) and one Markdown file per note in `notes/`. A note's
//! title and tags live in TOML front matter between `+++` lines:
//!
//! ```text
//! +++
//! title = "Groceries"
//! tags = ["home"]
//! +++
//! Eggs, milk.
//! ```
//!
//! Nothing here knows about callers or approvals: that is the policy's job.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The manifest's file name.
pub const MANIFEST: &str = "notes.toml";
/// Where the notes are.
pub const NOTES_DIR: &str = "notes";
/// Where `note.publish` "publishes" to.
pub const OUTBOX_DIR: &str = "outbox";
/// The tag that keeps a note from every agent.
pub const PRIVATE_TAG: &str = "private";

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error("no {MANIFEST} in {0} (run `notes init` there)")]
    NotFound(PathBuf),
    #[error("no note {0:?}")]
    NoNote(String),
    #[error("invalid note id {0:?}: use lowercase letters, digits and `-`")]
    BadId(String),
    #[error("{0} is invalid: {1}")]
    Invalid(PathBuf, String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    id: String,
    name: String,
}

/// One note: its id (the file name without `.md`), front matter and body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Note {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub body: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FrontMatter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
}

/// Whether `tags` hold the [`PRIVATE_TAG`] (case-insensitive).
pub fn is_private(tags: &[String]) -> bool {
    tags.iter().any(|t| t.eq_ignore_ascii_case(PRIVATE_TAG))
}

impl Note {
    pub fn is_private(&self) -> bool {
        is_private(&self.tags)
    }

    fn parse(id: &str, text: &str) -> Result<Self, String> {
        let (front, body) = match text.strip_prefix("+++\n") {
            Some(rest) => match rest.split_once("\n+++") {
                Some((front, body)) => (front, body.strip_prefix('\n').unwrap_or(body)),
                None => return Err("the front matter has no closing +++".into()),
            },
            None => ("", text),
        };
        let front: FrontMatter = toml::from_str(front).map_err(|e| e.to_string())?;
        Ok(Self {
            id: id.to_owned(),
            title: front.title.unwrap_or_else(|| id.to_owned()),
            tags: front.tags,
            body: body.to_owned(),
        })
    }

    fn render(&self) -> String {
        let front = FrontMatter {
            title: Some(self.title.clone()),
            tags: self.tags.clone(),
        };
        // Two plain fields: serializing can't fail.
        let front = toml::to_string(&front).unwrap_or_default();
        format!("+++\n{front}+++\n{}", self.body)
    }
}

/// An open workspace.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
    manifest: Manifest,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `title` as a note id: lowercase letters and digits, `-` between words.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        "note".to_owned()
    } else {
        out.to_owned()
    }
}

impl Workspace {
    /// Makes `root` a workspace (keeping one that is already there).
    pub fn init(root: &Path, name: Option<&str>) -> Result<Self, WorkspaceError> {
        fs::create_dir_all(root.join(NOTES_DIR))?;
        if !root.join(MANIFEST).exists() {
            let name = name.map(str::to_owned).unwrap_or_else(|| {
                root.file_name()
                    .map_or_else(|| "notes".into(), |n| n.to_string_lossy().into_owned())
            });
            let manifest = Manifest {
                id: uuid::Uuid::new_v4().to_string(),
                name,
            };
            let text = toml::to_string(&manifest).unwrap_or_default();
            fs::write(root.join(MANIFEST), text)?;
        }
        Self::open(root)
    }

    /// The workspace at `root` (its canonical path).
    pub fn open(root: &Path) -> Result<Self, WorkspaceError> {
        let manifest_path = root.join(MANIFEST);
        let text = match fs::read_to_string(&manifest_path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceError::NotFound(root.to_owned()));
            }
            Err(e) => return Err(e.into()),
        };
        let manifest = toml::from_str(&text)
            .map_err(|e| WorkspaceError::Invalid(manifest_path, e.to_string()))?;
        Ok(Self {
            root: fs::canonicalize(root)?,
            manifest,
        })
    }

    /// The nearest directory at or above `dir` with a `notes.toml`.
    pub fn find(dir: &Path) -> Option<PathBuf> {
        dir.ancestors()
            .find(|d| d.join(MANIFEST).is_file())
            .map(Path::to_path_buf)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn id(&self) -> &str {
        &self.manifest.id
    }

    pub fn name(&self) -> &str {
        &self.manifest.name
    }

    fn path_of(&self, id: &str) -> Result<PathBuf, WorkspaceError> {
        if !valid_id(id) {
            return Err(WorkspaceError::BadId(id.to_owned()));
        }
        Ok(self.root.join(NOTES_DIR).join(format!("{id}.md")))
    }

    /// The note `id`.
    pub fn get(&self, id: &str) -> Result<Note, WorkspaceError> {
        let path = self.path_of(id)?;
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(WorkspaceError::NoNote(id.to_owned()));
            }
            Err(e) => return Err(e.into()),
        };
        Note::parse(id, &text).map_err(|e| WorkspaceError::Invalid(path, e))
    }

    /// Every note, by id. Files that don't parse are skipped.
    pub fn list(&self) -> Result<Vec<Note>, WorkspaceError> {
        let mut notes = Vec::new();
        let dir = match fs::read_dir(self.root.join(NOTES_DIR)) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(notes),
            Err(e) => return Err(e.into()),
        };
        for entry in dir {
            let path = entry?.path();
            let Some(id) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".md"))
            else {
                continue;
            };
            if let Ok(note) = self.get(id) {
                notes.push(note);
            }
        }
        notes.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(notes)
    }

    /// Writes `note` (creating or replacing its file).
    pub fn write(&self, note: &Note) -> Result<(), WorkspaceError> {
        let path = self.path_of(&note.id)?;
        fs::create_dir_all(self.root.join(NOTES_DIR))?;
        fs::write(path, note.render())?;
        Ok(())
    }

    /// A new note, with an id made from its title (`-2`, `-3`, ... when
    /// taken).
    pub fn create(
        &self,
        title: &str,
        body: &str,
        tags: Vec<String>,
    ) -> Result<Note, WorkspaceError> {
        let base = slug(title);
        let mut id = base.clone();
        let mut n = 1;
        while self.path_of(&id)?.exists() {
            n += 1;
            id = format!("{base}-{n}");
        }
        let note = Note {
            id,
            title: title.to_owned(),
            tags,
            body: body.to_owned(),
        };
        self.write(&note)?;
        Ok(note)
    }

    pub fn delete(&self, id: &str) -> Result<(), WorkspaceError> {
        match fs::remove_file(self.path_of(id)?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(WorkspaceError::NoNote(id.to_owned()))
            }
            other => Ok(other?),
        }
    }

    /// Copies the note to `outbox/<id>.md`: the pretend "publish".
    pub fn publish(&self, note: &Note) -> Result<PathBuf, WorkspaceError> {
        let dir = self.root.join(OUTBOX_DIR);
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.md", note.id));
        fs::write(&path, note.render())?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn notes_round_trip_through_front_matter() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::init(tmp.path(), Some("mine")).unwrap();
        assert_eq!(ws.name(), "mine");
        let note = ws
            .create("Hello, World!", "body\n", vec!["a".into()])
            .unwrap();
        assert_eq!(note.id, "hello-world");
        assert_eq!(ws.get("hello-world").unwrap(), note);
        assert_eq!(
            ws.create("Hello world", "", vec![]).unwrap().id,
            "hello-world-2"
        );
        assert_eq!(ws.list().unwrap().len(), 2);
        // A hand-written note without front matter.
        fs::write(tmp.path().join("notes/plain.md"), "just text").unwrap();
        assert_eq!(ws.get("plain").unwrap().title, "plain");
        assert!(matches!(ws.get("../x"), Err(WorkspaceError::BadId(_))));
        // init keeps the existing id.
        assert_eq!(Workspace::init(tmp.path(), None).unwrap().id(), ws.id());
    }
}
