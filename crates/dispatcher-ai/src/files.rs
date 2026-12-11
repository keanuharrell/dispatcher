//! Reading and writing `prompts/` and `evals/` through the workspace's
//! [`WorkspaceStore`], with revisions and comment-preserving saves.
//!
//! Nothing is cached: every action re-reads the file (they are small), so
//! hand edits, `git pull` and other clients are always seen.

use std::path::{Path, PathBuf};

use dispatcher_core::action::{ActionContext, ActionError};
use dispatcher_core::events::Event;
use dispatcher_core::state::{WorkspaceHandle, Workspaces};
use dispatcher_core::toml_merge::{self, KnownKeys};
use dispatcher_core::{RequestId, Revision, StoreError, WorkspaceStore};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

/// Upper bound on `-2`, `-3`, … suffixes tried when slugs collide.
const MAX_SLUG_SUFFIX: u32 = 10_000;

/// Which kind of file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Prompt,
    Eval,
}

impl Kind {
    /// The directory under the workspace root.
    pub fn dir(self) -> &'static str {
        match self {
            Self::Prompt => "prompts",
            Self::Eval => "evals",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Eval => "eval",
        }
    }

    /// The file of `id`, relative to the workspace root.
    pub fn path(self, id: &RequestId) -> PathBuf {
        Path::new(self.dir()).join(id.to_path())
    }
}

/// A file problem: a parse error or an unknown key.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, JsonSchema)]
pub struct FileDiagnostic {
    /// Relative to the workspace root.
    pub path: String,
    /// `error` (the file is skipped) or `warning`.
    pub severity: String,
    pub message: String,
}

/// The workspace an action targets.
pub fn resolve(cx: &ActionContext, selector: Option<&str>) -> Result<WorkspaceHandle, ActionError> {
    Ok(cx.service::<Workspaces>()?.resolve(selector)?)
}

/// Parses `id` as a file id (`support/triage`).
pub fn parse_id(kind: Kind, id: &str) -> Result<RequestId, ActionError> {
    RequestId::new(id)
        .map_err(|e| ActionError::invalid_input(format!("invalid {} id: {e}", kind.noun())))
}

fn store_error(e: StoreError) -> ActionError {
    ActionError::failed(e.to_string())
}

/// Reads and parses a file. `not_found` if it doesn't exist; `failed` with
/// the location if it doesn't parse.
pub fn read<T: DeserializeOwned + JsonSchema>(
    store: &dyn WorkspaceStore,
    kind: Kind,
    id: &RequestId,
) -> Result<(T, Revision, Vec<FileDiagnostic>), ActionError> {
    let path = kind.path(id);
    let text = match store.read_to_string(&path) {
        Ok(text) => text,
        Err(StoreError::NotFound(_)) => {
            return Err(ActionError::not_found(format!("no {} {id}", kind.noun()))
                .with_details(json!({ "id": id, "path": path })));
        }
        Err(e) => return Err(store_error(e)),
    };
    let value = parse::<T>(&path, &text).map_err(|d| {
        ActionError::failed(format!(
            "{} {id} could not be parsed: {}",
            kind.noun(),
            d.message
        ))
        .with_details(json!({ "id": id, "diagnostic": d }))
    })?;
    let warnings = unknown_key_warnings::<T>(&path, &text);
    Ok((value, Revision::of(&text), warnings))
}

fn parse<T: DeserializeOwned>(path: &Path, text: &str) -> Result<T, FileDiagnostic> {
    toml::from_str::<T>(text).map_err(|e| FileDiagnostic {
        path: path.display().to_string(),
        severity: "error".into(),
        message: e.to_string().trim().to_owned(),
    })
}

fn unknown_key_warnings<T: JsonSchema>(path: &Path, text: &str) -> Vec<FileDiagnostic> {
    toml_merge::unknown_keys(text, &KnownKeys::of::<T>())
        .into_iter()
        .map(|k| FileDiagnostic {
            path: path.display().to_string(),
            severity: "warning".into(),
            message: format!("unknown key `{}`", k.path),
        })
        .collect()
}

/// Parsed files by id, and diagnostics for the rest.
pub type Listing<T> = (Vec<(RequestId, T)>, Vec<FileDiagnostic>);

/// Every file under the kind's directory: `(id, parsed)` for those that
/// parse, and diagnostics for the rest (plus unknown-key warnings).
pub fn list<T: DeserializeOwned + JsonSchema>(
    store: &dyn WorkspaceStore,
    kind: Kind,
) -> Result<Listing<T>, ActionError> {
    let dir = Path::new(kind.dir());
    let mut items = Vec::new();
    let mut diagnostics = Vec::new();
    for path in store.list_files(dir).map_err(store_error)? {
        let Ok(rel) = path.strip_prefix(dir) else {
            continue;
        };
        if rel.extension().and_then(|e| e.to_str()) != Some("toml")
            || rel
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let Ok(id) = RequestId::from_path(rel) else {
            continue;
        };
        let text = match store.read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                diagnostics.push(FileDiagnostic {
                    path: path.display().to_string(),
                    severity: "error".into(),
                    message: e.to_string(),
                });
                continue;
            }
        };
        match parse::<T>(&path, &text) {
            Ok(value) => {
                diagnostics.extend(unknown_key_warnings::<T>(&path, &text));
                items.push((id, value));
            }
            Err(d) => diagnostics.push(d),
        }
    }
    Ok((items, diagnostics))
}

/// Writes `value` to the file of `id`, merging into the existing text so
/// comments and unknown keys survive.
///
/// - `expected`: the revision the caller last saw; a different one on disk
///   is a `conflict` (with `current_revision`).
/// - `must_exist`: `not_found` if the file is missing (updates).
pub fn save<T: Serialize + JsonSchema>(
    store: &dyn WorkspaceStore,
    kind: Kind,
    id: &RequestId,
    value: &T,
    expected: Option<Revision>,
    must_exist: bool,
) -> Result<Revision, ActionError> {
    let path = kind.path(id);
    let existing = match store.read_to_string(&path) {
        Ok(text) => Some(text),
        Err(StoreError::NotFound(_)) => None,
        Err(e) => return Err(store_error(e)),
    };
    match (&existing, expected) {
        (None, _) if must_exist => {
            return Err(ActionError::not_found(format!("no {} {id}", kind.noun())));
        }
        (Some(text), Some(expected)) if Revision::of(text) != expected => {
            return Err(conflict(kind, id, Some(Revision::of(text))));
        }
        (None, Some(_)) => return Err(conflict(kind, id, None)),
        _ => {}
    }
    let rendered = toml_merge::render(existing.as_deref(), value)
        .map_err(|e| ActionError::internal(format!("cannot render the {}: {e}", kind.noun())))?;
    store.write_atomic(&path, &rendered).map_err(store_error)?;
    Ok(Revision::of(&rendered))
}

/// Removes the file of `id`, checking `expected` first.
pub fn delete(
    store: &dyn WorkspaceStore,
    kind: Kind,
    id: &RequestId,
    expected: Option<Revision>,
) -> Result<(), ActionError> {
    let path = kind.path(id);
    let text = match store.read_to_string(&path) {
        Ok(text) => text,
        Err(StoreError::NotFound(_)) => {
            return Err(ActionError::not_found(format!("no {} {id}", kind.noun())));
        }
        Err(e) => return Err(store_error(e)),
    };
    if let Some(expected) = expected
        && Revision::of(&text) != expected
    {
        return Err(conflict(kind, id, Some(Revision::of(&text))));
    }
    store.remove_file(&path).map_err(store_error)
}

fn conflict(kind: Kind, id: &RequestId, current: Option<Revision>) -> ActionError {
    ActionError::conflict(format!(
        "{} {id} changed on disk since it was read",
        kind.noun()
    ))
    .with_details(json!({ "id": id, "current_revision": current }))
}

/// A free id for a new file named `name` in `folder`: `folder/slug`, then
/// `-2`, `-3`, … while a file exists.
pub fn new_id(
    store: &dyn WorkspaceStore,
    kind: Kind,
    folder: Option<&str>,
    name: &str,
) -> Result<RequestId, ActionError> {
    let folder = folder
        .map(|f| f.trim_matches('/'))
        .filter(|f| !f.is_empty());
    let slug = RequestId::slugify(name);
    let make = |suffix: Option<u32>| {
        let stem = match suffix {
            Some(n) => format!("{slug}-{n}"),
            None => slug.clone(),
        };
        let id = match folder {
            Some(folder) => format!("{folder}/{stem}"),
            None => stem,
        };
        parse_id(kind, &id)
    };
    let first = make(None)?;
    if !store.exists(&kind.path(&first)).map_err(store_error)? {
        return Ok(first);
    }
    for n in 2..MAX_SLUG_SUFFIX {
        let id = make(Some(n))?;
        if !store.exists(&kind.path(&id)).map_err(store_error)? {
            return Ok(id);
        }
    }
    Err(ActionError::conflict(format!(
        "too many {}s named {slug:?}",
        kind.noun()
    )))
}

/// Tells subscribers a prompt or eval file changed.
pub fn changed(cx: &ActionContext, handle: &WorkspaceHandle, kind: Kind, id: &RequestId) {
    cx.events().emit(Event::WorkspaceChanged {
        workspace_id: handle.id().to_owned(),
        path: kind.path(id).display().to_string(),
    });
}
