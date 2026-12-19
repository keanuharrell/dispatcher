# Notes: an app on the Windlass kernel

A tiny local-first notes app, built to answer one question: how much work
is a new agent-ready product on the Windlass kernel (`crates/windlass-*`)?
It uses only `windlass-*` crates and ordinary external crates, never
Dispatcher's or Quarry's. It is the worked example behind the "Build an
app" guide.

What you get: Markdown notes in a git-friendly directory, a `notes` CLI,
a per-user daemon, approvals in your terminal, an MCP server for Claude
Code, Codex, Cursor and others, and a policy that keeps notes tagged
`private` away from every agent.

## A session

```console
$ notes init journal --name Journal
workspace "Journal" at /Users/me/journal (agents may use it)
$ cd journal
$ notes new Groceries --tag home --body "eggs, milk"
saved groceries
$ notes new Diary --tag private --body "thoughts about eggs"
saved diary
$ notes search eggs
diary: thoughts about eggs
groceries: eggs, milk
```

A coding agent runs the same CLI (detected from `CLAUDECODE`,
`CODEX_SANDBOX`, ... or `NOTES_CALLER=agent:<name>`). Reads are allowed,
the private note doesn't exist for it, and writes wait for you:

```console
$ NOTES_CALLER=agent:demo notes search eggs
groceries: eggs, milk
$ NOTES_CALLER=agent:demo notes get diary
error: Agent "demo" (via the CLI) cannot run note.get: notes tagged private are the user's alone
$ NOTES_CALLER=agent:demo notes new Plan        # no daemon: nobody can approve, exit 3
error: Agent "demo" (via the CLI) wants to run note.create on "Plan"
The user must approve it, but no Notes daemon is running to ask them (this call ran in-process). Ask the user to run `notes daemon start` and `notes approvals watch` in a terminal of their own, then retry.
```

With the daemon running and `notes approvals watch` open in your terminal:

```console
$ notes daemon start
started daemon (pid 59507) on ~/Library/Application Support/notes/notes.sock
$ notes approvals watch                        # your terminal
? Claude Code (via the CLI) wants to run note.create on "Plan"
Allow note.create? [y]es once / [s]ession / [n]o:

$ notes new Plan --body "ship it"               # the agent's terminal
waiting for the user's approval in `notes approvals watch` (asked by builtin:writes: changes to notes ask)
saved plan
```

Over MCP (`notes mcp config --client claude-code` prints the config) the
agent gets five tools (`note.list`, `note.get`, `note.search`,
`note.create`, `note.update`; `--tools all` adds `note.delete` and
`note.publish`), and `note.list`/`note.search` never return the diary.

## The files, in the order to write them

| # | File | Lines (code) | What it is |
|---|---|---|---|
| 1 | `src/workspace.rs` | 232 | `notes.toml`, `notes/*.md`, TOML front matter. Plain Rust: no kernel. |
| 2 | `src/lib.rs` | 77 | `NOTES: AppIdentity`, the `Notes` product, `registry()`: everything assembled. |
| 3 | `src/actions.rs` | 353 | Eight actions: `workspace.init`, `note.list/get/create/update/delete/search/publish`. |
| 4 | `src/policy/fixed.toml`, `builtin.toml` | 47 | The rules, as data. |
| 5 | `src/policy/rule.rs` | 74 | `NoteRule` (`policy_rule!`): the `workspace` and `tags` conditions. |
| 6 | `src/policy/mod.rs` | 98 | The target and its resolver, the engine and `EnginePolicy`, the prompt. |
| 7 | `src/mcp.rs` | 36 | Tool groups, hidden actions, instructions. |
| 8 | `src/main.rs` | 195 | The note commands (clap), their output, and the `AppRuntime` the kernel's standard commands run on. |
| | `Cargo.toml` | 39 | |

Code lines exclude blank lines, comments and `#[cfg(test)]` modules.
Roughly: 580 lines are the app itself (workspace + action bodies), 220
policy (its domain only: the target, the conditions, the rules). The
surface glue was 700 lines in the first version (a `daemon.rs`, a
`backend.rs` that filled in each call's workspace, and 433 lines of
`main.rs`); with the kernel's standard commands (`windlass-cli`'s `clap`
feature) it is `main.rs`'s `AppRuntime` and `main`, about 85 lines.

### 1. The workspace (`workspace.rs`)

Ordinary file handling: init with a generated id, open, list, get, write,
delete, a slug for ids. Write and test it first; nothing in it knows about
callers.

### 2. Identity and product (`lib.rs`)

```rust
pub const NOTES: AppIdentity =
    AppIdentity::new("notes", "Notes", "NOTES", env!("CARGO_PKG_VERSION"))
        .with_socket_file("notes.sock");

pub enum Notes {}
impl Product for Notes {
    type Event = windlass_core::events::Event; // no events of its own
    const NO_RESPONDER_MESSAGE: &'static str = "...";
    // ... four more texts
}
```

`AppIdentity` is every name the kernel needs (socket, `NOTES_*` variables,
keychain service, MCP server name, audit and known-roots paths). `Product`
is the registry's type parameter and the words approvals use. `registry()`
puts the actions, the policy, the audit log, the approval broker and the
kernel's `approval.*` actions together; the CLI, the daemon and the tests
all build the app through it.

### 3. Actions (`actions.rs`)

Each action is an input struct, an output struct (both `JsonSchema`), a
`SideEffect` and a `run`:

```rust
impl Action for NoteCreate {
    const ID: &'static str = "note.create";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = CreateInput;
    type Output = Note;
    fn run(&self, cx: ActionContext, input: CreateInput) -> BoxFuture<...> { ... }
}
```

`note.publish` is `External`: it only copies the note to `outbox/`, but
the policy treats it as leaving the machine (asks every time, and MCP
marks the tool open-world). Handlers that act on a note check the target
the user approved (`cx.approved_target::<NoteTarget>()`) and refuse if
the note changed while the approval waited.

### 4–6. Policy (`policy/`)

The rules are TOML, checked first match wins: the app's fixed rules, then
the user's `policy.toml` (`$NOTES_POLICY_FILE`), then the built-in ones.

| rule | what | decision |
|---|---|---|
| `fixed:workspace-init` | `workspace.init` | deny |
| `fixed:policy` | `policy.rules`, `policy.test` | deny |
| `fixed:known-roots` | a workspace the user didn't approve | deny |
| `fixed:private` | any `note.*` on a note tagged `private` | deny |
| `builtin:delete` | `note.delete` | ask, every time |
| `builtin:external` | `note.publish` | ask, every time |
| `builtin:writes` | `note.create`, `note.update` | ask; "allow for session" |
| `builtin:reads` | `note.list`, `note.get`, `note.search` | allow |
| `builtin:ask` | anything else | ask |

The user's own CLI does anything; agents and MCP clients go through the
rules. Three pieces make that work:

- **The resolver** (`resolve` in `policy/mod.rs`) runs before the rules:
  it opens the call's workspace, checks it against the user's known roots
  (`notes init` adds one; a copy of the workspace elsewhere is refused),
  and reads the note's tags from its front matter. That is the target the
  `tags` and `workspace` conditions match.
- **`NoteRule`** is `windlass_core::policy_rule!` with those two
  conditions; each condition matches, describes itself and, for an
  unapproved workspace, explains which one and how to approve it.
- **`policy()`** is the kernel's `EnginePolicy` over the engine, with the
  resolver and one hook, the app's prompt ("Claude Code wants to run
  note.create on "Plan""). `policy.rules` and `policy.test` are the
  kernel's (`register_policy_actions`), for the user only.

`note.list` and `note.search` touch many notes at once, so no per-call
rule can hide one of them. Their handlers drop every note the rules would
deny `note.get` on (`PolicyEngine::visible`): the one `fixed:private` rule hides
the diary everywhere.

### 7. MCP (`mcp.rs`)

The `McpProduct`: two tool groups, `workspace.init` hidden, the
`workspace` argument hidden from every `note.*` tool over stdio. One
daemon serves every workspace of the user: the CLI and `notes mcp` name
theirs as their connection's client root, and the actions read
`cx.client_root()` when the input names none. Over HTTP (`notes daemon
run --mcp-http`), `?root=` on the URL does the same.

### 8. The CLI (`main.rs`)

clap commands (`init`, `list`, `get`, `new`, `edit`, `rm`, `search`,
`publish`), each a call to one action through `windlass_cli::commands::open`,
plus the human output. The rest is the kernel's (`windlass_cli::commands`,
flattened into the parser): `daemon run|start|stop|restart|status`,
`approvals ...`, `policy rules|test`, `mcp`, `mcp config`, `actions list`,
`call`, `setup`, `completions`. `NotesApp` (an `AppRuntime`) tells them how to build the
registry in-process and in the daemon, what MCP serves and on which port;
`windlass_cli::run_main` prints errors, picks the exit code and flushes the
audit log.

## What the kernel gave for free

| Crate | What Notes didn't have to write |
|---|---|
| `windlass-core` | The registry: JSON Schemas from the types, input validation, the approval pipeline, per-call target resolution, session grants, audit records, jobs, events. The rule engine: rule files, fixed/user/built-in tiers, first match wins, explanations, the user's file reloaded on change. `approval.*` actions (and "agents never answer approvals"). `KnownRoots`. `FileAudit` (JSON Lines, rotation, redaction). |
| `windlass-protocol` | The daemon protocol: JSON-RPC over a private Unix socket, the handshake that fixes each connection's caller, the client, build ids and upgrade checks. |
| `windlass-daemon` | The daemon process: single-instance lock, socket lifecycle, idle exit, replacing an outdated daemon, job cleanup, logging. |
| `windlass-cli` | Every standard command and its clap types (`daemon run/start/stop/restart/status`, MCP over HTTP, `mcp`, `mcp config`, `actions`, `call`, `setup`, `completions`), sending the workspace as the client root, `main`'s error and exit-code handling, choosing the daemon or in-process (`--daemon`, `--no-daemon`, `$CI`), starting the daemon, the approvals console (`list`, `watch`, `allow`, `deny`, `grants`, `revoke`), coding-agent detection, the "waiting for approval" notice, exit codes (3 when nobody can approve), MCP config snippets for six clients. |
| `windlass-mcp` | The MCP server: tools from action specs (compact schemas, annotations from side effects), tool groups, hidden actions and arguments, the stdio transport, one daemon connection per MCP client, reconnects, approval errors with a hint. |
| `windlass-keychain` | Not used: Notes has no secrets. An app that needs one adds `windlass_keychain` as its `SecretStore` (service `NOTES.keychain_service`) and its actions read it with `cx.secret_store()`. |

What was harder than it should be is listed in
[`docs/plans/example-friction.md`](../../docs/plans/example-friction.md).

## Running it

```sh
cargo run -p windlass-example-notes -- init /tmp/journal
cargo run -p windlass-example-notes -- -w /tmp/journal new "First note" --body hello
cargo test -p windlass-example-notes
```

The tests use a temp `HOME`, their own sockets and no agent variables, and
stop every daemon they start.
