//! The app's actions: everything it can do, for people, the CLI, coding
//! agents and MCP clients alike. Each is a typed input, a typed output, a
//! side effect and a handler; the kernel does the rest (schemas,
//! validation, policy, approvals, audit, events).

use std::path::PathBuf;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::action::{Action, ActionContext, ActionError, RegistryError, SideEffect};
use windlass_core::known_roots::KnownRoots;

use crate::policy::{NoteTarget, NotesEngine};
use crate::workspace::{Note, Workspace, WorkspaceError};
use crate::{Notes, NotesHome};

pub fn register(
    builder: &mut windlass_core::action::RegistryBuilder<Notes>,
) -> Result<(), RegistryError> {
    builder
        .register(WorkspaceInit)?
        .register(NoteList)?
        .register(NoteGet)?
        .register(NoteCreate)?
        .register(NoteUpdate)?
        .register(NoteDelete)?
        .register(NoteSearch)?
        .register(NotePublish)?;
    Ok(())
}

fn error(e: WorkspaceError) -> ActionError {
    match e {
        WorkspaceError::NotFound(_) | WorkspaceError::NoNote(_) => {
            ActionError::not_found(e.to_string())
        }
        WorkspaceError::BadId(_) => ActionError::invalid_input(e.to_string()),
        WorkspaceError::Invalid(..) | WorkspaceError::Io(_) => ActionError::failed(e.to_string()),
    }
}

/// The workspace `named` in the input, else the client's root (the CLI's
/// or `notes mcp`'s workspace), else the registry's default.
fn open(cx: &ActionContext, named: Option<&str>) -> Result<Workspace, ActionError> {
    let named = named.or_else(|| cx.client_root().and_then(|p| p.to_str()));
    cx.service::<NotesHome>()?.open(named).map_err(error)
}

/// The handler side of an approval: refuse a note that changed (gained
/// `private`, say) between the approval and the run.
fn check_approved(cx: &ActionContext, ws: &Workspace, note: &Note) -> Result<(), ActionError> {
    match cx.approved_target::<NoteTarget>() {
        Some(approved) if approved.tags != NoteTarget::of(ws, note).tags => Err(
            ActionError::conflict("the note changed while waiting for approval; try again"),
        ),
        _ => Ok(()),
    }
}

/// One `async move` block per action, without the boilerplate.
macro_rules! run {
    ($body:expr) => {
        async move { $body }.boxed()
    };
}

/// Every note action's `workspace` field.
#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
pub struct At {
    /// The workspace (absolute path of the directory with notes.toml).
    /// Default: the client's (the one around the CLI's current directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct InitInput {
    /// The directory to make a workspace (absolute).
    pub path: String,
    /// Its name; default: the directory's name.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct InitOutput {
    pub root: PathBuf,
    pub id: String,
    pub name: String,
}

#[derive(Debug)]
pub struct WorkspaceInit;

impl Action for WorkspaceInit {
    const ID: &'static str = "workspace.init";
    const TITLE: &'static str = "Create Workspace";
    const DESCRIPTION: &'static str = "Makes a directory a notes workspace (keeping one that is \
        there) and approves it for agents.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = InitInput;
    type Output = InitOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: InitInput,
    ) -> BoxFuture<'static, Result<InitOutput, ActionError>> {
        run!({
            let ws = Workspace::init(input.path.as_ref(), input.name.as_deref()).map_err(error)?;
            cx.service::<KnownRoots>()?
                .add(cx.caller(), ws.root(), ws.id())
                .map_err(|e| ActionError::denied(e.to_string()))?;
            Ok(InitOutput {
                root: ws.root().to_owned(),
                id: ws.id().to_owned(),
                name: ws.name().to_owned(),
            })
        })
    }
}

/// A note without its body.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct NoteSummary {
    pub id: String,
    pub title: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListInput {
    #[serde(flatten)]
    pub at: At,
    /// Only notes with this tag.
    #[serde(default)]
    pub tag: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListOutput {
    pub notes: Vec<NoteSummary>,
}

/// The notes `cx`'s caller may see: those the rules wouldn't deny it
/// `note.get` on.
fn visible_notes(cx: &ActionContext, ws: &Workspace) -> Result<Vec<Note>, ActionError> {
    let notes = ws.list().map_err(error)?;
    Ok(cx.service::<NotesEngine>()?.visible(
        cx.caller(),
        NoteGet::ID,
        NoteGet::SIDE_EFFECT,
        notes,
        |n| NoteTarget::of(ws, n),
    ))
}

#[derive(Debug)]
pub struct NoteList;

impl Action for NoteList {
    const ID: &'static str = "note.list";
    const TITLE: &'static str = "List Notes";
    const DESCRIPTION: &'static str = "Lists the workspace's notes (id, title, tags).";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListInput;
    type Output = ListOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ListInput,
    ) -> BoxFuture<'static, Result<ListOutput, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            let notes = visible_notes(&cx, &ws)?
                .into_iter()
                .filter(|n| input.tag.as_ref().is_none_or(|t| n.tags.contains(t)))
                .map(|n| NoteSummary {
                    id: n.id,
                    title: n.title,
                    tags: n.tags,
                })
                .collect();
            Ok(ListOutput { notes })
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct IdInput {
    #[serde(flatten)]
    pub at: At,
    /// The note's id (its file name without `.md`).
    pub id: String,
}

#[derive(Debug)]
pub struct NoteGet;

impl Action for NoteGet {
    const ID: &'static str = "note.get";
    const TITLE: &'static str = "Open Note";
    const DESCRIPTION: &'static str = "Returns a note: title, tags and Markdown body.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = IdInput;
    type Output = Note;

    fn run(
        &self,
        cx: ActionContext,
        input: IdInput,
    ) -> BoxFuture<'static, Result<Note, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            let note = ws.get(&input.id).map_err(error)?;
            check_approved(&cx, &ws, &note)?;
            Ok(note)
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CreateInput {
    #[serde(flatten)]
    pub at: At,
    pub title: String,
    /// Markdown.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug)]
pub struct NoteCreate;

impl Action for NoteCreate {
    const ID: &'static str = "note.create";
    const TITLE: &'static str = "New Note";
    const DESCRIPTION: &'static str = "Creates a note; its id is made from the title.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = CreateInput;
    type Output = Note;

    fn run(
        &self,
        cx: ActionContext,
        input: CreateInput,
    ) -> BoxFuture<'static, Result<Note, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            ws.create(&input.title, &input.body, input.tags)
                .map_err(error)
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct UpdateInput {
    #[serde(flatten)]
    pub at: At,
    pub id: String,
    /// The new title; default: unchanged.
    #[serde(default)]
    pub title: Option<String>,
    /// The new body; default: unchanged.
    #[serde(default)]
    pub body: Option<String>,
    /// The new tags; default: unchanged.
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct NoteUpdate;

impl Action for NoteUpdate {
    const ID: &'static str = "note.update";
    const TITLE: &'static str = "Edit Note";
    const DESCRIPTION: &'static str = "Replaces a note's title, body or tags (what is given).";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = UpdateInput;
    type Output = Note;

    fn run(
        &self,
        cx: ActionContext,
        input: UpdateInput,
    ) -> BoxFuture<'static, Result<Note, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            let mut note = ws.get(&input.id).map_err(error)?;
            check_approved(&cx, &ws, &note)?;
            note.title = input.title.unwrap_or(note.title);
            note.body = input.body.unwrap_or(note.body);
            note.tags = input.tags.unwrap_or(note.tags);
            ws.write(&note).map_err(error)?;
            Ok(note)
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Done {
    pub id: String,
}

#[derive(Debug)]
pub struct NoteDelete;

impl Action for NoteDelete {
    const ID: &'static str = "note.delete";
    const TITLE: &'static str = "Delete Note";
    const DESCRIPTION: &'static str = "Deletes a note's file.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = IdInput;
    type Output = Done;

    fn run(
        &self,
        cx: ActionContext,
        input: IdInput,
    ) -> BoxFuture<'static, Result<Done, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            let note = ws.get(&input.id).map_err(error)?;
            check_approved(&cx, &ws, &note)?;
            ws.delete(&note.id).map_err(error)?;
            Ok(Done { id: note.id })
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchInput {
    #[serde(flatten)]
    pub at: At,
    /// Text to find in titles and bodies (case-insensitive).
    pub query: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Match {
    pub id: String,
    pub title: String,
    /// The first line that matches.
    pub line: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchOutput {
    pub matches: Vec<Match>,
}

#[derive(Debug)]
pub struct NoteSearch;

impl Action for NoteSearch {
    const ID: &'static str = "note.search";
    const TITLE: &'static str = "Search Notes";
    const DESCRIPTION: &'static str = "Finds notes whose title or body contains the text.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = SearchInput;
    type Output = SearchOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SearchInput,
    ) -> BoxFuture<'static, Result<SearchOutput, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            let query = input.query.to_lowercase();
            let matches = visible_notes(&cx, &ws)?
                .into_iter()
                .filter_map(|n| {
                    let line = std::iter::once(n.title.as_str())
                        .chain(n.body.lines())
                        .find(|l| l.to_lowercase().contains(&query))?;
                    Some(Match {
                        line: line.trim().chars().take(120).collect(),
                        id: n.id,
                        title: n.title,
                    })
                })
                .collect();
            Ok(SearchOutput { matches })
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Published {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Debug)]
pub struct NotePublish;

impl Action for NotePublish {
    const ID: &'static str = "note.publish";
    const TITLE: &'static str = "Publish Note";
    const DESCRIPTION: &'static str = "Publishes a note (to the workspace's outbox/ folder: a \
        stand-in for a real blog or gist).";
    // As if it left the machine: the rules treat it as such.
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = IdInput;
    type Output = Published;

    fn run(
        &self,
        cx: ActionContext,
        input: IdInput,
    ) -> BoxFuture<'static, Result<Published, ActionError>> {
        run!({
            let ws = open(&cx, input.at.workspace.as_deref())?;
            let note = ws.get(&input.id).map_err(error)?;
            check_approved(&cx, &ws, &note)?;
            let path = ws.publish(&note).map_err(error)?;
            Ok(Published { id: note.id, path })
        })
    }
}
