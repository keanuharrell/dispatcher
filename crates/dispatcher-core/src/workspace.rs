//! Loading, saving and browsing a workspace directory (ARCHITECTURE.md §5).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, WorkspaceError};
use crate::id::{FOLDER_FILE, RequestId, validate_segment};
use crate::model::{Environment, FORMAT_VERSION, Folder, LocalConfig, Manifest, Method, Request};
use crate::store::{FsStore, WorkspaceStore};
use crate::toml_merge;

/// The manifest file name; it marks the workspace root.
pub const MANIFEST_FILE: &str = "dispatcher.toml";
/// Directory holding environment files.
pub const ENVIRONMENTS_DIR: &str = "environments";
/// Directory holding request files.
pub const REQUESTS_DIR: &str = "requests";
/// Local, gitignored state directory.
pub const LOCAL_DIR: &str = ".dispatcher";
/// Per-developer overrides, relative to the workspace root.
pub const LOCAL_FILE: &str = ".dispatcher/local.toml";
/// Name of the default environment created by [`Workspace::init`].
pub const DEFAULT_ENVIRONMENT: &str = "dev";

/// Walks up from `start` looking for a directory containing `dispatcher.toml`.
pub fn find_root(start: &Path) -> Option<PathBuf> {
    let start = if start.is_file() {
        start.parent()?
    } else {
        start
    };
    start
        .ancestors()
        .find(|dir| dir.join(MANIFEST_FILE).is_file())
        .map(Path::to_path_buf)
}

/// Content hash of a file as it is on disk, used for optimistic concurrency:
/// a save that expects one revision fails if the file now has another.
///
/// It is FNV-1a (64-bit) of the file's bytes: stable across Rust releases and
/// platforms, so revisions can be handed to clients and compared later.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Revision(u64);

impl Revision {
    /// The revision of these file contents.
    pub fn of(bytes: impl AsRef<[u8]>) -> Self {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let hash = bytes
            .as_ref()
            .iter()
            .fold(OFFSET, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
        Self(hash)
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl fmt::Debug for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Revision({self})")
    }
}

impl FromStr for Revision {
    type Err = std::num::ParseIntError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        u64::from_str_radix(s, 16).map(Self)
    }
}

// Serialized as a hex string: JSON clients (JavaScript) can't hold a u64.
impl Serialize for Revision {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Revision {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Revision {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Revision".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "Content hash of a file on disk (16 hex digits). Pass it back when saving to detect concurrent edits.",
            "pattern": "^[0-9a-f]{1,16}$"
        })
    }
}

/// How bad a [`Diagnostic`] is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The file loaded, but something in it is ignored (such as an unknown key).
    Warning,
    /// The file couldn't be loaded and was skipped.
    #[default]
    Error,
}

/// A problem with one workspace file. With [`Severity::Error`] the file was
/// skipped; with [`Severity::Warning`] it loaded. Either way, the rest of the
/// workspace loaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Diagnostic {
    /// File path relative to the workspace root.
    pub path: PathBuf,
    /// Whether the file was skipped (error) or loaded (warning).
    #[serde(default)]
    pub severity: Severity,
    /// What's wrong.
    pub message: String,
    /// 1-based line, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// 1-based column (in characters), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
}

impl Diagnostic {
    fn new(path: &Path, message: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            severity: Severity::Error,
            message: message.into(),
            line: None,
            column: None,
        }
    }

    /// Warnings for keys in `content` that `T` doesn't know. They are kept
    /// on save (see [`toml_merge`]) but otherwise ignored.
    fn unknown_keys<T: JsonSchema>(path: &Path, content: &str) -> Vec<Self> {
        let known = toml_merge::KnownKeys::of::<T>();
        toml_merge::unknown_keys(content, &known)
            .into_iter()
            .map(|key| {
                let mut diag = Self::new(
                    path,
                    format!(
                        "unknown key `{}` is ignored (it is kept when the file is saved)",
                        key.path
                    ),
                );
                diag.severity = Severity::Warning;
                if let Some(offset) = key.offset {
                    let (line, column) = line_column(content, offset);
                    diag.line = Some(line);
                    diag.column = Some(column);
                }
                diag
            })
            .collect()
    }

    fn from_toml(path: &Path, input: &str, err: &toml::de::Error) -> Self {
        let mut diag = Self::new(path, err.message().trim_end());
        if let Some(span) = err.span() {
            let (line, column) = line_column(input, span.start);
            diag.line = Some(line);
            diag.column = Some(column);
        }
        diag
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
            if let Some(column) = self.column {
                write!(f, ":{column}")?;
            }
        }
        write!(f, ": {}", self.message)
    }
}

fn line_column(input: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(input.len());
    let before = input.get(..offset).unwrap_or(input);
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let column = before.get(line_start..).map_or(0, |s| s.chars().count()) + 1;
    (line, column)
}

/// A node of the request tree shown in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TreeNode {
    /// A folder under `requests/`.
    Folder {
        /// Display name: `name` from its folder.toml, else the directory name.
        name: String,
        /// Path relative to `requests/`, such as `users`.
        path: String,
        /// The `order` from its folder.toml (child slugs), as written.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        order: Vec<String>,
        /// The children listed in `order` first, in that order; then folders,
        /// then requests, each sorted by name.
        children: Vec<TreeNode>,
    },
    /// A request.
    Request {
        /// The request id.
        id: RequestId,
        /// Display name.
        name: String,
        /// HTTP method.
        method: Method,
    },
}

impl TreeNode {
    fn sort_key(&self) -> (bool, String, String) {
        match self {
            Self::Folder { name, path, .. } => (false, name.to_lowercase(), path.clone()),
            Self::Request { id, name, .. } => (true, name.to_lowercase(), id.to_string()),
        }
    }

    /// Its path under `requests/` (a request's id).
    fn path(&self) -> &str {
        match self {
            Self::Folder { path, .. } => path,
            Self::Request { id, .. } => id.as_str(),
        }
    }

    /// The last segment of its path: what a folder.toml `order` lists.
    fn slug(&self) -> &str {
        let path = self.path();
        path.rsplit('/').next().unwrap_or(path)
    }
}

/// The position of `slug` in a folder.toml `order` (first occurrence), or
/// `usize::MAX` for children it doesn't list.
fn rank(order: &[String], slug: &str) -> usize {
    order.iter().position(|s| s == slug).unwrap_or(usize::MAX)
}

/// The requests of `tree` in the order to run them (`dispatch run` on a
/// folder): depth first, each folder's children ordered by its folder.toml
/// `order` (`root_order` for the top level, see
/// [`Workspace::root_order`]), then by path, so a workspace without
/// folder.toml files runs in path order.
pub fn run_order<'a>(
    tree: &'a [TreeNode],
    root_order: &[String],
) -> Vec<(&'a RequestId, &'a Method)> {
    fn walk<'a>(
        nodes: &'a [TreeNode],
        order: &[String],
        out: &mut Vec<(&'a RequestId, &'a Method)>,
    ) {
        let mut nodes: Vec<&TreeNode> = nodes.iter().collect();
        // Path order, segment by segment, after the listed children.
        nodes.sort_by_cached_key(|n| {
            (
                rank(order, n.slug()),
                n.path().split('/').collect::<Vec<_>>(),
            )
        });
        for node in nodes {
            match node {
                TreeNode::Folder {
                    order, children, ..
                } => walk(children, order, out),
                TreeNode::Request { id, method, .. } => out.push((id, method)),
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, root_order, &mut out);
    out
}

#[derive(Clone, Debug)]
struct Loaded<T> {
    value: T,
    revision: Revision,
}

/// What [`Workspace::create`] writes. The manifest id is always new.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewWorkspace {
    /// Workspace display name.
    pub name: String,
    /// The default environment; the first environment when `None`.
    pub default_environment: Option<String>,
    /// Workspace-wide variables (the manifest's `[vars]`).
    pub vars: IndexMap<String, String>,
    /// Environments by key (file stem), in order. Empty means one `dev`
    /// environment named "Development".
    pub environments: IndexMap<String, Environment>,
}

/// An open workspace: the manifest, environments, requests and local config,
/// plus diagnostics for files that couldn't be loaded.
#[derive(Debug)]
pub struct Workspace {
    store: Arc<dyn WorkspaceStore>,
    manifest: Manifest,
    environments: BTreeMap<String, Environment>,
    requests: BTreeMap<RequestId, Loaded<Request>>,
    /// folder.toml files by folder path (relative to `requests/`, `""` for
    /// the top level).
    folders: BTreeMap<String, Folder>,
    local: Option<LocalConfig>,
    diagnostics: Vec<Diagnostic>,
}

impl Workspace {
    /// Finds the workspace containing `start` (see [`find_root`]) and loads it
    /// from the filesystem.
    pub fn open(start: &Path) -> Result<Self, WorkspaceError> {
        let root = find_root(start).ok_or(WorkspaceError::ManifestMissing)?;
        Self::load(Arc::new(FsStore::new(root)))
    }

    /// Loads a workspace. A missing or invalid manifest is an error; a broken
    /// request or environment file becomes a [`Diagnostic`] and is skipped.
    pub fn load(store: Arc<dyn WorkspaceStore>) -> Result<Self, WorkspaceError> {
        let (manifest, warnings) = load_manifest(store.as_ref())?;
        let mut ws = Self {
            store,
            manifest,
            environments: BTreeMap::new(),
            requests: BTreeMap::new(),
            folders: BTreeMap::new(),
            local: None,
            diagnostics: warnings,
        };
        for path in ws.store.list_files(Path::new(ENVIRONMENTS_DIR))? {
            ws.reload_file(&path)?;
        }
        for path in ws.store.list_files(Path::new(REQUESTS_DIR))? {
            ws.reload_file(&path)?;
        }
        ws.reload_file(Path::new(LOCAL_FILE))?;
        Ok(ws)
    }

    /// Creates a new workspace: `dispatcher.toml` (new id, format 1, default
    /// environment `dev`), `environments/dev.toml`, an empty `requests/`, and a
    /// `.gitignore` ignoring `.dispatcher/` if there is no `.gitignore` yet.
    /// Then loads it.
    pub fn init(store: Arc<dyn WorkspaceStore>, name: &str) -> Result<Self, WorkspaceError> {
        Self::create(
            store,
            &NewWorkspace {
                name: name.to_owned(),
                ..NewWorkspace::default()
            },
        )
    }

    /// Creates a new workspace from `spec`: `dispatcher.toml` (new id,
    /// format 1), one file per environment (an environment file that already
    /// exists is kept as is), an empty `requests/`, and a `.gitignore`
    /// ignoring `.dispatcher/` if there is no `.gitignore` yet. Then loads it.
    ///
    /// Without environments, a `dev` environment named "Development" is
    /// created. The default environment is `spec.default_environment`, else
    /// the first environment; it must be one of them.
    pub fn create(
        store: Arc<dyn WorkspaceStore>,
        spec: &NewWorkspace,
    ) -> Result<Self, WorkspaceError> {
        if store.exists(Path::new(MANIFEST_FILE))? {
            return Err(WorkspaceError::AlreadyInitialized);
        }
        let mut environments = spec.environments.clone();
        if environments.is_empty() {
            environments.insert(
                DEFAULT_ENVIRONMENT.to_owned(),
                Environment {
                    name: Some("Development".to_owned()),
                    ..Default::default()
                },
            );
        }
        for key in environments.keys() {
            validate_segment(key).map_err(|reason| WorkspaceError::Serialize {
                what: format!("environment {key:?}"),
                message: reason.to_string(),
            })?;
        }
        let default_environment = match &spec.default_environment {
            Some(key) if !environments.contains_key(key) => {
                return Err(WorkspaceError::Serialize {
                    what: "manifest".to_owned(),
                    message: format!("default environment {key:?} is not one of the environments"),
                });
            }
            Some(key) => key.clone(),
            // Not empty: a default `dev` was added above.
            None => environments.keys().next().cloned().unwrap_or_default(),
        };
        let manifest = Manifest {
            format: FORMAT_VERSION,
            name: spec.name.clone(),
            id: uuid::Uuid::new_v4().to_string(),
            default_environment: Some(default_environment),
            vars: spec.vars.clone(),
        };
        for (key, environment) in &environments {
            let path = Path::new(ENVIRONMENTS_DIR).join(format!("{key}.toml"));
            if !store.exists(&path)? {
                store.write_atomic(&path, &render(None, environment, "environment")?)?;
            }
        }
        store.create_dir_all(Path::new(REQUESTS_DIR))?;
        if !store.exists(Path::new(".gitignore"))? {
            store.write_atomic(Path::new(".gitignore"), &format!("{LOCAL_DIR}/\n"))?;
        }
        // The manifest goes last: if anything above failed, `create` can be retried.
        store.write_atomic(
            Path::new(MANIFEST_FILE),
            &render(None, &manifest, "manifest")?,
        )?;
        Self::load(store)
    }

    /// The store this workspace reads and writes through.
    pub fn store(&self) -> &Arc<dyn WorkspaceStore> {
        &self.store
    }

    /// The manifest (`dispatcher.toml`).
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Environments by key (file stem), sorted by key.
    pub fn environments(&self) -> impl Iterator<Item = (&str, &Environment)> {
        self.environments.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// The environment with this key (file stem), such as `dev`.
    pub fn environment(&self, key: &str) -> Option<&Environment> {
        self.environments.get(key)
    }

    /// All loaded requests, sorted by id.
    pub fn requests(&self) -> impl Iterator<Item = (&RequestId, &Request)> {
        self.requests.iter().map(|(id, r)| (id, &r.value))
    }

    /// A request and the revision of its file as loaded.
    pub fn request(&self, id: &RequestId) -> Option<(&Request, Revision)> {
        self.requests.get(id).map(|r| (&r.value, r.revision))
    }

    /// The folder.toml of the folder at `path` (relative to `requests/`,
    /// `""` for the top level), if present and valid.
    pub fn folder(&self, path: &str) -> Option<&Folder> {
        self.folders.get(path)
    }

    /// Every loaded folder.toml, by folder path (`""` for the top level).
    pub fn folders(&self) -> impl Iterator<Item = (&str, &Folder)> {
        self.folders.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// The top-level `order` (`requests/folder.toml`), which the tree's
    /// roots follow. Pass it to [`run_order`].
    pub fn root_order(&self) -> &[String] {
        self.folder("").map_or(&[], |f| f.order.as_slice())
    }

    /// `.dispatcher/local.toml`, if present and valid.
    pub fn local(&self) -> Option<&LocalConfig> {
        self.local.as_ref()
    }

    /// Problems with files that were skipped.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// Creates or overwrites a request file and returns its new revision.
    ///
    /// An existing file is updated in place, keeping comments and formatting.
    /// If `expected` is `Some`, the file on disk must still have that revision,
    /// otherwise nothing is written and [`WorkspaceError::Conflict`] is
    /// returned. `None` writes unconditionally (use it to create).
    ///
    /// An existing file that isn't valid TOML is replaced.
    pub fn save_request(
        &mut self,
        id: &RequestId,
        request: &Request,
        expected: Option<Revision>,
    ) -> Result<Revision, WorkspaceError> {
        let path = id.to_workspace_path();
        let existing = self.read_optional(&path)?;
        self.check_revision(id, existing.as_deref(), expected)?;
        let content = toml_merge::render_styled(
            existing.as_deref(),
            request,
            &toml_merge::KnownKeys::of::<Request>(),
            &[
                toml_merge::InlineEntries {
                    path: "expect.json",
                    order: request.expect.json.keys().map(String::as_str).collect(),
                },
                toml_merge::InlineEntries {
                    path: "capture",
                    order: request.capture.keys().map(String::as_str).collect(),
                },
            ],
        )
        .map_err(|e| WorkspaceError::Serialize {
            what: "request".to_owned(),
            message: e.to_string(),
        })?;
        self.store.write_atomic(&path, &content)?;
        let revision = Revision::of(&content);
        self.diagnostics.retain(|d| d.path != path);
        self.diagnostics
            .extend(Diagnostic::unknown_keys::<Request>(&path, &content));
        self.requests.insert(
            id.clone(),
            Loaded {
                value: request.clone(),
                revision,
            },
        );
        Ok(revision)
    }

    /// Deletes a request file. With `expected`, fails with
    /// [`WorkspaceError::Conflict`] if the file changed on disk.
    pub fn delete_request(
        &mut self,
        id: &RequestId,
        expected: Option<Revision>,
    ) -> Result<(), WorkspaceError> {
        let path = id.to_workspace_path();
        let Some(existing) = self.read_optional(&path)? else {
            self.requests.remove(id);
            return Err(WorkspaceError::RequestNotFound(id.clone()));
        };
        self.check_revision(id, Some(&existing), expected)?;
        self.store.remove_file(&path)?;
        self.requests.remove(id);
        self.diagnostics.retain(|d| d.path != path);
        Ok(())
    }

    /// Writes `environments/<key>.toml`, keeping the file's comments and
    /// formatting (it is created if missing). The key must be a valid file
    /// stem.
    pub fn save_environment(
        &mut self,
        key: &str,
        environment: &Environment,
    ) -> Result<(), WorkspaceError> {
        validate_segment(key).map_err(|reason| WorkspaceError::Serialize {
            what: format!("environment {key:?}"),
            message: reason.to_string(),
        })?;
        let path = Path::new(ENVIRONMENTS_DIR).join(format!("{key}.toml"));
        let existing = self.read_optional(&path)?;
        let content = render(existing.as_deref(), environment, "environment")?;
        self.store.write_atomic(&path, &content)?;
        self.diagnostics.retain(|d| d.path != path);
        self.diagnostics
            .extend(Diagnostic::unknown_keys::<Environment>(&path, &content));
        self.environments
            .insert(key.to_owned(), environment.clone());
        Ok(())
    }

    /// Writes the folder.toml of the folder at `path` (relative to
    /// `requests/`, `""` for the top level), keeping the file's comments,
    /// key order and unknown keys (it is created if missing). Each segment
    /// of `path` must be a valid file name.
    pub fn save_folder(&mut self, path: &str, folder: &Folder) -> Result<(), WorkspaceError> {
        let invalid = |reason: String| WorkspaceError::Serialize {
            what: format!("folder {path:?}"),
            message: reason,
        };
        let mut file = PathBuf::from(REQUESTS_DIR);
        for segment in path.split('/').filter(|s| !s.is_empty()) {
            validate_segment(segment).map_err(|reason| invalid(reason.to_string()))?;
            file.push(segment);
        }
        file.push(FOLDER_FILE);
        let existing = self.read_optional(&file)?;
        let content = render(existing.as_deref(), folder, "folder")?;
        self.store.write_atomic(&file, &content)?;
        self.diagnostics.retain(|d| d.path != file);
        self.diagnostics
            .extend(Diagnostic::unknown_keys::<Folder>(&file, &content));
        self.folders.insert(path.to_owned(), folder.clone());
        Ok(())
    }

    /// Re-reads one file (a path relative to the workspace root), for example
    /// after a file watcher reported a change. A deleted file is dropped from
    /// the workspace; a broken one becomes a diagnostic. Paths that aren't
    /// workspace files are ignored.
    ///
    /// The manifest is strict as in [`Workspace::load`]: if it's missing or
    /// invalid, an error is returned and the old manifest is kept.
    pub fn reload_file(&mut self, path: &Path) -> Result<(), WorkspaceError> {
        let kind = classify(path);
        if matches!(kind, FileKind::Other) {
            return Ok(());
        }
        if matches!(kind, FileKind::Manifest) {
            let (manifest, warnings) = load_manifest(self.store.as_ref())?;
            self.manifest = manifest;
            self.diagnostics.retain(|d| d.path != path);
            self.diagnostics.extend(warnings);
            return Ok(());
        }
        self.diagnostics.retain(|d| d.path != path);
        let content = self.read_optional(path)?;
        match kind {
            FileKind::Environment(key) => {
                self.environments.remove(&key);
                let Some(content) = content else {
                    return Ok(());
                };
                if let Err(reason) = validate_segment(&key) {
                    self.diagnostics.push(Diagnostic::new(
                        path,
                        format!("invalid environment name: {reason}"),
                    ));
                    return Ok(());
                }
                if let Some(env) = self.parse::<Environment>(path, &content) {
                    self.environments.insert(key, env);
                }
            }
            FileKind::Request(rel) => {
                let id = match RequestId::from_path(&rel) {
                    Ok(id) => id,
                    Err(e) => {
                        if content.is_some() {
                            self.diagnostics.push(Diagnostic::new(path, e.to_string()));
                        }
                        return Ok(());
                    }
                };
                self.requests.remove(&id);
                let Some(content) = content else {
                    return Ok(());
                };
                if let Some(request) = self.parse::<Request>(path, &content) {
                    let revision = Revision::of(&content);
                    self.requests.insert(
                        id,
                        Loaded {
                            value: request,
                            revision,
                        },
                    );
                }
            }
            FileKind::Local => {
                self.local = content.and_then(|c| self.parse::<LocalConfig>(path, &c));
            }
            FileKind::Folder(folder) => {
                self.folders.remove(&folder);
                if let Some(meta) = content.and_then(|c| self.parse::<Folder>(path, &c)) {
                    self.folders.insert(folder, meta);
                }
            }
            FileKind::Manifest | FileKind::Other => {}
        }
        Ok(())
    }

    /// Re-reads one request file. See [`Workspace::reload_file`].
    pub fn reload_request(&mut self, id: &RequestId) -> Result<(), WorkspaceError> {
        self.reload_file(&id.to_workspace_path())
    }

    /// The request tree: in each folder, the children its folder.toml
    /// `order` lists first, in that order; then folders, then requests, each
    /// group sorted by display name (case-insensitive). Folders show their
    /// folder.toml `name` when set.
    pub fn tree(&self) -> Vec<TreeNode> {
        #[derive(Default)]
        struct Dir {
            folders: BTreeMap<String, Dir>,
            requests: Vec<TreeNode>,
        }

        fn build(dir: Dir, prefix: &str, folders: &BTreeMap<String, Folder>) -> Vec<TreeNode> {
            let mut nodes: Vec<TreeNode> = dir
                .folders
                .into_iter()
                .map(|(dir_name, sub)| {
                    let path = if prefix.is_empty() {
                        dir_name.clone()
                    } else {
                        format!("{prefix}/{dir_name}")
                    };
                    let children = build(sub, &path, folders);
                    let meta = folders.get(&path);
                    TreeNode::Folder {
                        name: meta
                            .and_then(|m| m.name.clone())
                            .filter(|n| !n.trim().is_empty())
                            .unwrap_or(dir_name),
                        order: meta.map(|m| m.order.clone()).unwrap_or_default(),
                        path,
                        children,
                    }
                })
                .chain(dir.requests)
                .collect();
            let order = folders.get(prefix).map_or(&[][..], |m| m.order.as_slice());
            nodes.sort_by_cached_key(|node| (rank(order, node.slug()), node.sort_key()));
            nodes
        }

        let mut root = Dir::default();
        for (id, loaded) in &self.requests {
            let mut dir = &mut root;
            if let Some(folder) = id.folder() {
                for segment in folder.split('/') {
                    dir = dir.folders.entry(segment.to_owned()).or_default();
                }
            }
            dir.requests.push(TreeNode::Request {
                id: id.clone(),
                name: loaded.value.name.clone(),
                method: loaded.value.method.clone(),
            });
        }
        build(root, "", &self.folders)
    }

    fn read_optional(&self, path: &Path) -> Result<Option<String>, WorkspaceError> {
        match self.store.read_to_string(path) {
            Ok(s) => Ok(Some(s)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn check_revision(
        &self,
        id: &RequestId,
        existing: Option<&str>,
        expected: Option<Revision>,
    ) -> Result<(), WorkspaceError> {
        let Some(expected) = expected else {
            return Ok(());
        };
        let current = existing.map(Revision::of);
        if current == Some(expected) {
            Ok(())
        } else {
            Err(WorkspaceError::Conflict {
                id: id.clone(),
                current,
            })
        }
    }

    /// Parses a file, recording an error diagnostic if it's broken, or a
    /// warning per unknown key if it isn't.
    fn parse<T: DeserializeOwned + JsonSchema>(&mut self, path: &Path, content: &str) -> Option<T> {
        match toml::from_str(content) {
            Ok(value) => {
                self.diagnostics
                    .extend(Diagnostic::unknown_keys::<T>(path, content));
                Some(value)
            }
            Err(e) => {
                self.diagnostics
                    .push(Diagnostic::from_toml(path, content, &e));
                None
            }
        }
    }
}

enum FileKind {
    Manifest,
    Environment(String),
    /// Path relative to `requests/`.
    Request(PathBuf),
    /// A folder.toml: the folder's path relative to `requests/` (`/`
    /// separators, `""` for the top level).
    Folder(String),
    Local,
    Other,
}

fn classify(path: &Path) -> FileKind {
    if path == Path::new(MANIFEST_FILE) {
        return FileKind::Manifest;
    }
    if path == Path::new(LOCAL_FILE) {
        return FileKind::Local;
    }
    if path.extension().and_then(|e| e.to_str()) != Some("toml") {
        return FileKind::Other;
    }
    if path.parent() == Some(Path::new(ENVIRONMENTS_DIR))
        && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
    {
        return FileKind::Environment(stem.to_owned());
    }
    if let Ok(rel) = path.strip_prefix(REQUESTS_DIR) {
        if rel.file_name().and_then(|n| n.to_str()) != Some(FOLDER_FILE) {
            return FileKind::Request(rel.to_path_buf());
        }
        let folder: Option<Vec<&str>> = rel
            .parent()
            .map(|p| p.components().map(|c| c.as_os_str().to_str()).collect())
            .unwrap_or(Some(Vec::new()));
        if let Some(segments) = folder {
            return FileKind::Folder(segments.join("/"));
        }
    }
    FileKind::Other
}

/// Loads and validates `dispatcher.toml`, with warnings for unknown keys.
fn load_manifest(
    store: &dyn WorkspaceStore,
) -> Result<(Manifest, Vec<Diagnostic>), WorkspaceError> {
    let path = Path::new(MANIFEST_FILE);
    let content = match store.read_to_string(path) {
        Ok(s) => s,
        Err(StoreError::NotFound(_)) => return Err(WorkspaceError::ManifestMissing),
        Err(e) => return Err(e.into()),
    };
    let invalid = |e: &toml::de::Error| {
        WorkspaceError::InvalidManifest(Diagnostic::from_toml(path, &content, e))
    };
    // Check the version before the schema: a newer format may have other fields.
    let table: toml::Table = toml::from_str(&content).map_err(|e| invalid(&e))?;
    if let Some(found) = table.get("format").and_then(toml::Value::as_integer)
        && found != i64::from(FORMAT_VERSION)
    {
        return Err(WorkspaceError::UnsupportedFormat {
            found,
            supported: FORMAT_VERSION,
        });
    }
    let manifest: Manifest = toml::from_str(&content).map_err(|e| invalid(&e))?;
    if uuid::Uuid::parse_str(&manifest.id).is_err() {
        return Err(WorkspaceError::InvalidManifest(Diagnostic::new(
            path,
            format!("id {:?} is not a UUID", manifest.id),
        )));
    }
    let warnings = Diagnostic::unknown_keys::<Manifest>(path, &content);
    Ok((manifest, warnings))
}

fn render<T: Serialize + JsonSchema>(
    existing: Option<&str>,
    value: &T,
    what: &str,
) -> Result<String, WorkspaceError> {
    toml_merge::render(existing, value).map_err(|e| WorkspaceError::Serialize {
        what: what.to_owned(),
        message: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_is_stable() {
        // FNV-1a test vectors.
        assert_eq!(Revision::of(b"").to_string(), "cbf29ce484222325");
        assert_eq!(Revision::of(b"a").to_string(), "af63dc4c8601ec8c");
        let r = Revision::of(b"hello");
        assert_eq!(r.to_string().parse::<Revision>().unwrap(), r);
    }

    #[test]
    fn line_column_counts_chars() {
        assert_eq!(line_column("ab\ncdé\nx", 0), (1, 1));
        assert_eq!(line_column("ab\ncdé\nx", 3), (2, 1));
        assert_eq!(line_column("ab\ncdé\nx", 7), (2, 4));
        assert_eq!(line_column("ab\ncdé\nx", 8), (3, 1));
    }
}
