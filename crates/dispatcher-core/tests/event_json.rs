//! The exact JSON of every event and of a pending approval, as daemon
//! clients receive it. These strings are the wire format: a change here is
//! a protocol change, not a refactor.

use dispatcher_core::action::{
    ApprovalContext, ApprovalOutcome, Caller, ErrorCode, JobId, JobStatus, LogLevel,
    PendingApproval,
};
use dispatcher_core::events::Event;
use dispatcher_core::policy::RequestTarget;
use dispatcher_core::{CookieSource, SendMode};
use serde_json::json;

fn target() -> RequestTarget {
    RequestTarget {
        method: "POST".into(),
        url: "https://api.example.com/v2/users?token={{token}}".into(),
        path: "/v2/users?token={{token}}".into(),
        host: Some("api.example.com".into()),
        environment: Some("prod".into()),
        workspace: Some("Shop API".into()),
        workspace_id: Some("0b8f1c2e".into()),
        host_from_caller: true,
        host_from_environment: false,
        mode: SendMode::InPage,
        cookies: CookieSource::Browser,
    }
}

fn context() -> ApprovalContext {
    ApprovalContext {
        rule: "builtin:ask".into(),
        reason: "no rule allows it".into(),
        target: Some(target().into()),
    }
}

fn mcp() -> Caller {
    Caller::Mcp {
        client: "claude-code".into(),
    }
}

/// Every variant, with the JSON it must serialize to.
fn cases() -> Vec<(Event, &'static str)> {
    vec![
        (
            Event::ActionCompleted {
                id: "request.send".into(),
                caller: Caller::Ui {
                    client: "w1".into(),
                },
                duration_ms: 12,
                invocation_id: None,
            },
            r#"{"type":"action_completed","id":"request.send","caller":{"kind":"ui","client":"w1"},"duration_ms":12}"#,
        ),
        (
            Event::ActionFailed {
                id: "request.send".into(),
                caller: Caller::Agent {
                    session: "s1".into(),
                },
                code: ErrorCode::Denied,
                invocation_id: None,
            },
            r#"{"type":"action_failed","id":"request.send","caller":{"kind":"agent","session":"s1"},"code":"denied"}"#,
        ),
        (
            Event::ActionsChanged {
                added: vec!["mcp.github.search".into()],
                removed: vec![],
            },
            r#"{"type":"actions_changed","added":["mcp.github.search"],"removed":[]}"#,
        ),
        (
            Event::WorkspaceOpened {
                workspace_id: "w".into(),
                root: "/tmp/w".into(),
            },
            r#"{"type":"workspace_opened","workspace_id":"w","root":"/tmp/w"}"#,
        ),
        (
            Event::RequestChanged {
                workspace_id: "w".into(),
                id: "users/create-user".into(),
            },
            r#"{"type":"request_changed","workspace_id":"w","id":"users/create-user"}"#,
        ),
        (
            Event::WorkspaceChanged {
                workspace_id: "w".into(),
                path: "environments/dev.toml".into(),
            },
            r#"{"type":"workspace_changed","workspace_id":"w","path":"environments/dev.toml"}"#,
        ),
        (
            Event::ResponseReceived {
                workspace_id: "w".into(),
                request_id: "health".into(),
                response_id: "r1".into(),
            },
            r#"{"type":"response_received","workspace_id":"w","request_id":"health","response_id":"r1"}"#,
        ),
        (
            Event::JobStarted {
                job_id: JobId::from_string("j1"),
                action: "request.send".into(),
                caller: Caller::Cli { client: "c".into() },
            },
            r#"{"type":"job_started","job_id":"j1","action":"request.send","caller":{"kind":"cli","client":"c"}}"#,
        ),
        (
            Event::JobProgress {
                job_id: JobId::from_string("j1"),
                message: Some("half".into()),
                fraction: Some(0.5),
            },
            r#"{"type":"job_progress","job_id":"j1","message":"half","fraction":0.5}"#,
        ),
        (
            Event::JobProgress {
                job_id: JobId::from_string("j1"),
                message: None,
                fraction: None,
            },
            r#"{"type":"job_progress","job_id":"j1","message":null,"fraction":null}"#,
        ),
        (
            Event::JobLog {
                job_id: JobId::from_string("j1"),
                level: LogLevel::Warn,
                message: "careful".into(),
            },
            r#"{"type":"job_log","job_id":"j1","level":"warn","message":"careful"}"#,
        ),
        (
            Event::JobFinished {
                job_id: JobId::from_string("j1"),
                status: JobStatus::Failed,
                error_code: Some(ErrorCode::Cancelled),
            },
            r#"{"type":"job_finished","job_id":"j1","status":"failed","error_code":"cancelled"}"#,
        ),
        (
            Event::ApprovalRequested {
                approval_id: "a1".into(),
                caller: mcp(),
                action: "request.send".into(),
                summary: "MCP client wants to send".into(),
                input: json!({"id": "health", "token": "••••"}),
                created_ms: 1,
                expires_ms: 2,
                grantable: true,
                grant_scope: None,
                context: None,
                invocation_id: None,
            },
            r#"{"type":"approval_requested","approval_id":"a1","caller":{"kind":"mcp","client":"claude-code"},"action":"request.send","summary":"MCP client wants to send","input":{"id":"health","token":"••••"},"created_ms":1,"expires_ms":2}"#,
        ),
        (
            Event::ApprovalRequested {
                approval_id: "a2".into(),
                caller: Caller::AgentCli {
                    harness: "codex".into(),
                },
                action: "request.send".into(),
                summary: "Codex (via the CLI) wants to send".into(),
                input: json!({"id": "health"}),
                created_ms: 3,
                expires_ms: 4,
                grantable: false,
                grant_scope: Some("write requests to api.example.com in prod".into()),
                context: Some(Box::new(context())),
                invocation_id: None,
            },
            r#"{"type":"approval_requested","approval_id":"a2","caller":{"kind":"agent_cli","harness":"codex"},"action":"request.send","summary":"Codex (via the CLI) wants to send","input":{"id":"health"},"created_ms":3,"expires_ms":4,"grantable":false,"grant_scope":"write requests to api.example.com in prod","context":{"rule":"builtin:ask","reason":"no rule allows it","request":{"method":"POST","url":"https://api.example.com/v2/users?token={{token}}","path":"/v2/users?token={{token}}","host":"api.example.com","environment":"prod","workspace":"Shop API","workspace_id":"0b8f1c2e","host_from_caller":true,"mode":"in_page","cookies":"browser"}}}"#,
        ),
        (
            Event::ApprovalRequested {
                approval_id: "a3".into(),
                caller: mcp(),
                action: "workspace.create".into(),
                summary: "s".into(),
                input: json!({}),
                created_ms: 5,
                expires_ms: 6,
                grantable: true,
                grant_scope: None,
                context: Some(Box::new(ApprovalContext {
                    rule: "fixed:known-workspaces".into(),
                    reason: "r".into(),
                    target: None,
                })),
                invocation_id: None,
            },
            r#"{"type":"approval_requested","approval_id":"a3","caller":{"kind":"mcp","client":"claude-code"},"action":"workspace.create","summary":"s","input":{},"created_ms":5,"expires_ms":6,"context":{"rule":"fixed:known-workspaces","reason":"r"}}"#,
        ),
        (
            Event::ApprovalResolved {
                approval_id: "a1".into(),
                caller: mcp(),
                action: "request.send".into(),
                decision: ApprovalOutcome::AllowSession,
                by: Some(Caller::Ui { client: "w".into() }),
                reason: None,
                invocation_id: None,
            },
            r#"{"type":"approval_resolved","approval_id":"a1","caller":{"kind":"mcp","client":"claude-code"},"action":"request.send","decision":"allow_session","by":{"kind":"ui","client":"w"},"reason":null}"#,
        ),
        (
            Event::ApprovalResolved {
                approval_id: "a2".into(),
                caller: mcp(),
                action: "request.send".into(),
                decision: ApprovalOutcome::Expired,
                by: None,
                reason: Some("expired".into()),
                invocation_id: None,
            },
            r#"{"type":"approval_resolved","approval_id":"a2","caller":{"kind":"mcp","client":"claude-code"},"action":"request.send","decision":"expired","by":null,"reason":"expired"}"#,
        ),
        (
            Event::BrowserChanged {
                connected: true,
                peers: 1,
                capturing: false,
                captured: 3,
                sessions: 2,
            },
            r#"{"type":"browser_changed","connected":true,"peers":1,"capturing":false,"captured":3,"sessions":2}"#,
        ),
        (
            Event::AgentDelta {
                session: "s".into(),
                text: "hi".into(),
            },
            r#"{"type":"agent_delta","session":"s","text":"hi"}"#,
        ),
        (
            Event::AgentThinking {
                session: "s".into(),
                text: "looking".into(),
            },
            r#"{"type":"agent_thinking","session":"s","text":"looking"}"#,
        ),
        (
            Event::AgentToolCall {
                session: "s".into(),
                call_id: "c1".into(),
                action: "request.send".into(),
                input: json!({"id": "health"}),
            },
            r#"{"type":"agent_tool_call","session":"s","call_id":"c1","action":"request.send","input":{"id":"health"}}"#,
        ),
        (
            Event::AgentToolResult {
                session: "s".into(),
                call_id: "c1".into(),
                ok: true,
                summary: "200 OK".into(),
            },
            r#"{"type":"agent_tool_result","session":"s","call_id":"c1","ok":true,"summary":"200 OK"}"#,
        ),
        (
            Event::AgentFinished {
                session: "s".into(),
                stop_reason: "end_turn".into(),
            },
            r#"{"type":"agent_finished","session":"s","stop_reason":"end_turn"}"#,
        ),
    ]
}

#[test]
fn every_event_serializes_exactly_as_before() {
    for (event, expected) in cases() {
        assert_eq!(serde_json::to_string(&event).unwrap(), expected);
        let back: Event = serde_json::from_str(expected).unwrap();
        assert_eq!(serde_json::to_string(&back).unwrap(), expected);
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&event).unwrap()
        );
    }
}

#[test]
fn a_pending_approval_serializes_exactly_as_before() {
    let pending = PendingApproval {
        approval_id: "a2".into(),
        caller: mcp(),
        action: "request.send".into(),
        summary: "MCP client \"claude-code\" wants to send".into(),
        input: json!({"id": "health"}),
        created_ms: 3,
        expires_ms: 4,
        grantable: false,
        grant_scope: Some("write requests to api.example.com in prod".into()),
        context: Some(Box::new(context())),
        invocation_id: None,
    };
    let expected = r#"{"approval_id":"a2","caller":{"kind":"mcp","client":"claude-code"},"action":"request.send","summary":"MCP client \"claude-code\" wants to send","input":{"id":"health"},"created_ms":3,"expires_ms":4,"grantable":false,"grant_scope":"write requests to api.example.com in prod","context":{"rule":"builtin:ask","reason":"no rule allows it","request":{"method":"POST","url":"https://api.example.com/v2/users?token={{token}}","path":"/v2/users?token={{token}}","host":"api.example.com","environment":"prod","workspace":"Shop API","workspace_id":"0b8f1c2e","host_from_caller":true,"mode":"in_page","cookies":"browser"}}}"#;
    assert_eq!(serde_json::to_string(&pending).unwrap(), expected);
    let back: PendingApproval = serde_json::from_str(expected).unwrap();
    assert_eq!(serde_json::to_string(&back).unwrap(), expected);
}
