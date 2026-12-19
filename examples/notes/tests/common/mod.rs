//! An in-process registry on a temp workspace the user approved.

#![allow(dead_code, clippy::unwrap_used)]

use std::sync::Arc;

use notes::workspace::Workspace;
use notes::{Notes, NotesHome, Options, Registry};
use serde_json::{Value, json};
use tempfile::TempDir;
use windlass_core::action::{ActionError, ApprovalBroker, Caller, Invocation};
use windlass_core::known_roots::KnownRoots;

pub struct App {
    pub dir: TempDir,
    pub ws: Workspace,
    pub known: Arc<KnownRoots>,
    pub registry: Arc<Registry>,
}

pub fn user() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

pub fn mcp() -> Caller {
    Caller::Mcp {
        client: "test-client".into(),
    }
}

pub fn agent_cli() -> Caller {
    Caller::AgentCli {
        harness: "claude-code".into(),
    }
}

impl App {
    /// A workspace with a plain note (`groceries`) and a private one
    /// (`diary`), both mentioning eggs.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::init(&dir.path().join("ws"), Some("test")).unwrap();
        ws.create("Groceries", "eggs, milk", vec!["home".into()])
            .unwrap();
        ws.create("Diary", "thoughts about eggs", vec!["private".into()])
            .unwrap();
        let known = Arc::new(KnownRoots::memory());
        known.record(ws.root(), ws.id()).unwrap();
        let registry = notes::registry(Options {
            home: NotesHome {
                default: Some(ws.root().to_owned()),
            },
            known: Arc::clone(&known),
            policy_file: None,
            audit: None,
            broker: ApprovalBroker::no_responder(),
        })
        .unwrap();
        Self {
            dir,
            ws,
            known,
            registry,
        }
    }

    pub async fn call(
        &self,
        caller: Caller,
        action: &str,
        input: Value,
    ) -> Result<Value, ActionError> {
        self.registry
            .invoke(Invocation::new(action, input, caller))
            .await
    }

    /// `allow`, `ask` (denied because nobody can answer here) or `deny`.
    pub async fn outcome(&self, caller: Caller, action: &str, input: Value) -> &'static str {
        match self.call(caller, action, input).await {
            Ok(_) => "allow",
            Err(e) if e.message == <Notes as windlass_core::Product>::NO_RESPONDER_MESSAGE => "ask",
            Err(e) if e.code == windlass_core::action::ErrorCode::Denied => "deny",
            Err(e) => panic!("{action}: {e:?}"),
        }
    }
}

pub fn id(id: &str) -> Value {
    json!({ "id": id })
}
