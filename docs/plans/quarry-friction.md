# Quarry spike: where the kernel felt HTTP- or Dispatcher-shaped

Status: **findings from workstream W1-D, December 2026, updated after
W1-A (#91) extracted `windlass-core`, after W2-B moved the policy engine, after W2-D put Quarry on
`windlass-protocol`, `windlass-daemon` and `windlass-mcp` (F19–F26), and after `quarry/on-kernel`
moved Quarry onto the kernel's policy engine, secret stores, file audit and CLI helpers, and
after `quarry/round-2` moved it onto the round-2 kernel pieces (approval actions, known roots, CLI
daemon wiring, client root, MCP config and HTTP).** Input for seams S1 (approval
target) and S5 (policy engine) in [`windlass.md`](windlass.md), and for
the identity work.

Quarry (`crates/quarry-core`, `crates/quarry-cli`) is a database client.
It was first built on the public API of `dispatcher-core`; since #91 it
depends only on `windlass-core`, with its own `Product`
(`quarry_core::Quarry`: event type `QuarryEvent`, approval texts,
`SECRET_ENV_PREFIX = "QUARRY_SECRET_"`). No `dispatcher-*` or
`windlass-core` code changed for it. This file lists every place the
kernel got in the way: the file and type, what Quarry did instead, and
what the kernel should offer. Items are ordered by how much they decide
the kernel's shape.

## Status after #91

| Item | Status |
|---|---|
| F1 approval target | **Resolved**: `ApprovalContext::target: Option<ApprovalTarget>` |
| F2 policy-to-handler target | **Resolved**: `TargetCheck::Resolved(ApprovalTarget)`, `cx.approved_target::<T>()`; Quarry's `TargetLedger` is gone |
| F3 invocation id | **Resolved (W2-B)**: `InvocationId` on `Invocation`, `ActionContext`, `ResolveContext`, `PendingApproval`, action/approval events and `AuditRecord` |
| F4 async resolution with services | **Resolved (W2-B)**: per-action `TargetResolver` with `ResolveContext` (services, never the secret store), then `ApprovalPolicy::decide` |
| F5 reusable rule engine | **Resolved (W2-B)**: `windlass_core::policy` (`PolicyEngine<R: Rule>`, pluggable `Condition`s); **Quarry uses it** (`QuarryRule`, see "Quarry on the policy engine") |
| F6 fixed rules in the kernel | Partly (W2-B): the engine has a fixed-rule tier the product fills (Quarry's is `policy/fixed.toml`); no `user_only` spec flag yet |
| F7 per-call side effect | **Resolved (W2-B)**: `ApprovalTarget::with_effect`; the policy and the audit get the stronger of declared and per-call. Quarry's resolvers report it; `query.run` stays declared `External` (see below) |
| F8 text helpers | **Resolved**: `windlass_core::text` |
| F9 `policy_service` hook | **Resolved**: `ApprovalPolicy::shared_services` |
| F10 four ways to ask | **Resolved (W2-B)**: one `Ask` (`Ask::new`/`scoped`/`with_scope`/`with_context`, `Decision::into_ask`) and one broker entry (`ApprovalBroker::ask_for`); `Decision::Ask`/`AskScoped` and `ask`/`ask_scoped`/`ask_with` remain as wrappers |
| F11 approval messages | **Resolved**: `Product` constants (`CONSENT_RULE` stays in the kernel, generic enough) |
| F12 secrets naming and stores | **Resolved** (W2-F, migrated in `quarry/on-kernel`): `EnvSecretStore<Quarry>`, `windlass-keychain` |
| F13 audit sink and redaction | **Resolved** (W2-F, migrated in `quarry/on-kernel`): `FileAudit` with `redact_action` masking SQL literals |
| F14 agent detection, CLI helpers | **Resolved** (W2-F, migrated in `quarry/on-kernel`): `windlass-cli` |
| F15 product events | **Resolved**: `Product::Event`, `cx.event_bus::<E>()`; Quarry emits `QueryFinished` |
| F16 builder takes trait objects by value | **Resolved** (W2-F): `RegistryBuilder::shared_policy` / `shared_audit`; Quarry's `SharedAudit` is gone |
| F17 error code docs | Partly: `Internal` is generic; `Conflict` still documents `current_revision` |
| F18 `Caller::Cli` docs | **Resolved**: "the app's CLI" |
| F19 `approval.*` actions | **Resolved** (W2-G, migrated in `quarry/round-2`): `windlass_core::action::approval_actions` with Quarry's descriptions |
| F20 CLI daemon plumbing | **Resolved** (W2-G, migrated in `quarry/round-2`): `windlass-cli` (`CliApp`, `spawn`, `backend`, `daemon`, `approvals`, `agent_backend`); see F30 |
| F21 `mcp config --apply` | **Resolved** (W2-G, migrated in `quarry/round-2`): `quarry mcp config --apply`, `quarry setup` |
| F22 workspace per call | **Resolved** (W2-G, migrated in `quarry/round-2`): the CLI and `quarry mcp` send the workspace as the client root; `CallDefaults` is gone; the input field stays as an override (MCP HTTP, F31) |
| F23 hidden arguments per tool | **Resolved** (W2-G, migrated in `quarry/round-2`): one `("*", "workspace")` pattern |
| F24 no-responder timeout | **Resolved** (W2-G, migrated in `quarry/round-2`): Quarry's daemon tests set `QUARRY_TEST_NO_RESPONDER_MS=200` |
| F25 MCP over HTTP | **Resolved** (W2-G, migrated in `quarry/round-2`): `quarry daemon run --mcp-http` (127.0.0.1:7378), `quarry mcp config --http` |
| F26 named workspaces are unchecked | **Fixed** (fixed rule `known-workspaces`); the list is the kernel's `KnownRoots` since `quarry/round-2` (same file, Quarry's words) |
| F27 resolver errors fail the call | Open, small (`quarry/on-kernel`) |
| F28 a handler can't read the registry's specs | **Resolved** (wave 3, policy ergonomics): every built registry has an `ActionCatalog` service; the kernel's `policy.test` reads it. `ACTIONS` stays only as the table a test pins |
| F29 `FileAudit` loses records at exit | **Resolved** (`windlass/runtime-ergonomics`): `FileAudit` flushes on drop; `windlass_cli::run_main` flushes the process's log (`windlass_cli::audit`) |
| F30 `open_backend` can't send a client root | **Resolved** (`windlass/runtime-ergonomics`): `open_backend_at`, `CliApp::client_info_at`; Quarry's copy is gone |
| F31 MCP over HTTP has no client root | **Resolved** (`windlass/runtime-ergonomics`): `?root=` on the endpoint URL; Quarry's HTTP tools still take `workspace` (unchanged) |
| F32 `CliApp` texts the embedded `approval_required` path doesn't use | **Resolved** (`windlass/runtime-ergonomics`): `AgentCliBackend` treats an in-process `approval_required` as unanswerable (code kept, advice added, exit 3) |

What fit well, for the record: the `Action` trait, `ActionSpec` schemas,
`RegistryBuilder::register`, the `Services` type map, `ActionError` codes,
`Caller` (including `AgentCli`), `GrantScope::Key` and the invoke pipeline
(validate, policy, broker, handler, audit). Quarry's eight actions needed no
workaround there, and the approval broker worked unchanged in a test that
waits on a real `ask`.

## Quarry on the policy engine (done in `quarry/on-kernel`)

W2-B moved the rule engine into `windlass_core::policy`; `quarry/on-kernel`
put Quarry on it. `QuarryPolicy` no longer implements `check_with_target`
and holds no workspace handle:

1. **A rule type.** `quarry_core::policy::QuarryRule`, with the kernel's
   fields and Quarry's conditions over `CallTarget`: `connection` (names,
   `*` wildcards), `kind` (`read`, `write`, `ddl`, `unknown`), `tags` (any
   of them, case-insensitive), plus `workspace` (`approved`/`unapproved`)
   and `resolved` (`false`: what the call names doesn't exist). Conditions
   that need a connection fail with "`<action>` touches no connection".
2. **Fixed and built-in rules as data** (`policy/fixed.toml`,
   `policy/builtin.toml`). Fixed: `secrets`, `workspace-add`,
   `known-workspaces` (F26), `approvals`, `policy` (all deny). Built-in, in
   order: `query-save` (ask), `connection-add` (ask every time),
   `unresolved` (allow: the handler reports the error and its target check
   refuses anything that appears meanwhile), `prod` (`tags = ["prod",
   "production"]`, ask every time), `reads` (allow), `write`, `ddl` (ask;
   the grant key is `<connection>:<kind>`), `unknown` (ask every time),
   `read-actions` (`effect = "read"`, allow), `ask`. The ids keep the
   rule names approvals showed before (`builtin:ddl`, `builtin:prod`, ...).
   Reasons that depend on the call (the prod connection's name, the
   dangerous functions, the unapproved workspace) are filled in by Quarry
   for those rules; every other rule's reason is its `note`.
3. **Resolvers.** One `ResolveFn` (`policy::resolve_call`) for every action
   that reads a workspace and `workspace.init`, through
   `QuarryPolicy::resolvers`. It reads the `WorkspaceHandle` and
   `KnownWorkspaces` services, never a secret, and builds a `CallTarget`
   (workspace approval, resolved or not, the `DbTarget`, and the prompt
   text of `query.save` and `connection.add`, so those prompts live with
   resolution). The target reports `with_effect(Write)` for write, DDL and
   unknown SQL. `decide` turns the `CallTarget` back into what the handler
   checks: `Resolved(DbTarget)`, `Unresolved` or `NotApplicable`, as before.
4. **The policy.** `QuarryPolicy` holds an `Arc<PolicyEngine<QuarryRule>>`,
   shared as a service, with the user's file
   (`$QUARRY_POLICY_FILE`, else `<config dir>/quarry/policy.toml`).
   `policy.rules` and `policy.test` (`quarry policy rules|test`) list and
   explain it; both are user-only (fixed rule `policy`, hidden from MCP),
   since `policy.test` resolves any workspace it is given. No workspace
   file (`quarry.policy.toml`) yet: nothing asked for one.
5. **Invocation ids and effects** reach the audit log for free.

Decisions are pinned by `quarry-core/tests/policy_table.rs`, written before
the move and unchanged by it.

**`query.run` stays declared `External`.** The plan was to declare it
`Read` and let `with_effect` raise writes; but the MCP annotations come
from the declared effect, so `query.run` would be advertised
`readOnlyHint: true` while it can write after an approval. Until the
kernel splits reach from mutation (F7's second half), the resolvers set the
per-call effect and the audit keeps logging `query.run` as `external`.

### F27. A resolver's error fails the call (open, small)

`TargetResolver::resolve` returns `Err(ActionError)` to fail the
invocation before the policy runs. Quarry needs "couldn't resolve, let the
policy decide" (an unknown connection is allowed through, the handler
reports it), so its resolver never fails: it returns `Resolved` with a
`CallTarget { resolved: false }` and `decide` hands the handler
`TargetCheck::Unresolved`. Workable; a resolver returning `Unresolved`
with a reason the rules can match would be more direct.

### F28. A handler can't read the registry's specs (resolved in wave 3)

`policy.test` explains a hypothetical call, so it needs the tested
action's title and declared side effect. `ActionContext` doesn't expose the
registry's specs, so Quarry keeps a table built from its action types
(`policy::actions::ACTIONS`, tested against `registry.specs()`). Dispatcher
has the same need. A `cx.spec(id)` (or the specs as a service) would do.
**Resolved:** `RegistryBuilder::build` installs an `ActionCatalog` (the
built actions' specs) as a service; the kernel's `policy.test` reads it.

### F29. `FileAudit` can lose its last records at exit (resolved)

**Resolved** in `windlass/runtime-ergonomics`: `impl Drop for FileAudit` flushes, and `windlass_cli::run_main` flushes the log kept in `windlass_cli::audit` (a `static` is never dropped).

`FileAudit` writes on a background thread and doesn't flush when dropped,
so a short-lived CLI that returns from `main` can exit before the last
line is written. `quarry` keeps the sink in a `OnceLock` and calls
`flush()` before exiting. A flush in `Drop` (or a guard returned by
`open`) would make it impossible to forget.

### F30. `open_backend` can't send a client root (resolved)

**Resolved** in `windlass/runtime-ergonomics`: `windlass_cli::backend::open_backend_at(..., root, ...)` (and `windlass_cli::commands::open`); `quarry-cli/src/backend.rs` is now only Quarry's `AppRuntime`.

`windlass_cli::backend::open_backend` (and `spawn::connect`,
`connect_or_start`) initialize with `CliApp::client_info()`, which has no
root, so a CLI that wants the daemon to see its workspace as the client
root (F22) can't use it. `quarry-cli/src/backend.rs` repeats its steps
(about 60 lines) with `client_info().with_root(...)`, using the kernel's
`check_build`, `connect_or_start_as`, `outcome_message`,
`ForwardSecretEnv` and `AgentCliBackend`. A `root` on `open_backend` (or
on `CliApp`, used by `client_info`) would remove that.

### F31. MCP over HTTP has no client root (resolved)

**Resolved** in `windlass/runtime-ergonomics`: `?root=<percent-encoded absolute path>` on the endpoint URL is the client root of the session's calls (`windlass-mcp/tests/http_root.rs`). Quarry keeps its HTTP product, whose tools take `workspace`, so its HTTP clients are unchanged.

`windlass_mcp::http` builds one `McpServer::in_process` per session over
the daemon's backend: invocations carry no `client_root`, and nothing in
the request can set one. Quarry serves a second `McpProduct` there
(`quarry_daemon::mcp::http_product`) that doesn't hide `workspace`, so
HTTP clients name the workspace in every call (still checked against the
known workspaces). A per-session root (say `?root=` on the URL, checked
like a client root) would let HTTP clients configure it once.

### F32. The embedded `approval_required` path is the product's (resolved)

**Resolved** in `windlass/runtime-ergonomics`: the first option. `AgentCliBackend` keeps the `approval_required` code (the audit log and `cli.rs` still say so), appends "The user must approve it, <unanswerable_embedded>." and marks the process for exit 3; Quarry's `explain` is gone.

Quarry's in-process registry has no broker, so an agent's write fails
with `approval_required` (pinned by `quarry-cli/tests/cli.rs` and the
audit log), which `AgentCliBackend` passes through untouched
(`is_unanswerable` only knows `denied`). `quarry` keeps a few lines that
add `CliApp::unanswerable_embedded` to the message and map the code to 3.
Dispatcher instead builds its embedded host with a `NoResponder` broker
(`denied`). Either the kernel treats `approval_required` from an embedded
backend as unanswerable, or Quarry moves to a `NoResponder` broker (an
audit-visible change: `denied` instead of `approval_required`).

## Approval target (S1)

### F1. `ApprovalContext::request` is an HTTP request (resolved in #91)

- **Resolution:** `ApprovalContext { rule, reason, target: Option<ApprovalTarget> }`;
  an `ApprovalTarget` is a key plus the product's typed value and its JSON.
  Quarry shows its `DbTarget` (connection, tags, prod, kind, statements,
  SQL) under `database`; the approval test checks it arrives intact. The
  proposal below (`kind`, `resource`, `labels`) is not needed for display;
  a rule engine (F5) may still want a common `resource`/`labels` view.

Original finding:

- **Where:** `action/approval.rs`, `ApprovalContext { rule, reason, request: Option<RequestTarget> }`;
  `RequestTarget` is in `policy/target.rs` (method, URL, host, environment, headers).
- **Workaround:** Quarry sets `request: None` and writes the target into the
  prompt and `reason` strings: `Claude Code (via the CLI) wants to run a
  write on "local": DELETE FROM users`. Clients get no structured target, so
  an approvals panel can't show "connection `app` (prod), DDL, 3 statements"
  as fields, or highlight the SQL.
- **Kernel should offer:** a generic target, resolved without secrets:

  ```rust
  pub struct ApprovalTarget {
      pub kind: String,          // "http.request", "db.statement"
      pub resource: String,      // "api.example.com", "connection:app"
      pub summary: String,       // one line for people
      pub labels: Vec<String>,   // "prod", "write", "ddl"
      pub details: Value,        // product JSON: method/url/headers, or sql/kind/statements
  }
  ```

  `ApprovalContext.target: Option<ApprovalTarget>`. Dispatcher maps
  `RequestTarget` into it (`kind = "http.request"`, `details` = today's
  serialized `RequestTarget`) so its prompts and audit lines stay the same.

### F2. The policy can't hand its target to the handler (resolved in #91)

- **Resolution:** `ApprovalPolicy::check_with_target` returns the kernel's
  `TargetCheck` (`NotApplicable`, `Unresolved`, `Resolved(ApprovalTarget)`),
  and handlers read `cx.approved_target::<DbTarget>()`. Quarry's handlers
  resolve again and fail with `conflict` when the target changed, or when
  an `Unresolved` target now resolves. `TargetLedger`, its canonical-JSON
  key and its leaks are gone. The edited-during-approval test still
  passes.

Original finding:

- **Where:** `ApprovalPolicy::check_with_target` returns `TargetCheck`
  (`policy/target.rs`, HTTP only); `ActionContext::with_policy_check` is
  `pub(crate)`; `ActionContext::policy_target()` returns `&RequestTarget`.
- **Why it matters:** the same time-of-check/time-of-use problem
  `request.send` solves. A saved query (`queries/fix.sql`) or a connection
  file (its `prod` tag) can change while an approval is pending; the
  handler must run what was approved, not what is on disk now.
- **Workaround:** `quarry_core::policy::TargetLedger`, a service shared by
  the policy and the actions. The policy records the resolved `DbTarget`
  under `caller + action + canonical(input)`; the handler takes it, resolves
  again and fails with `conflict` if they differ. It works (test
  `a_saved_query_edited_during_the_approval_does_not_run`), but: two
  identical concurrent calls share a key; entries of calls that never reach
  the handler (denied, expired, `approval_required`) leak; and the key needs
  a hand-written canonical JSON form because the policy sees the raw input
  and the handler a re-serialized typed one.
- **Kernel should offer:** `check_with_target` returns
  `(Decision, Option<ResolvedTarget>)` where `ResolvedTarget` carries the
  `ApprovalTarget` (F1) plus an opaque product payload
  (`Arc<dyn Any + Send + Sync>`), and `ActionContext::approved_target::<T>()`
  downcasts it. Dispatcher's `TargetCheck` becomes that payload.

### F3. No invocation id (open)

Less pressing now that F2 doesn't need a key, but still wanted to link
audit records, approvals and job events.

- **Where:** `Invocation`, `ActionContext`, `ApprovalPolicy::check`.
- **Workaround:** the ledger key above, built from caller and input.
- **Kernel should offer:** an `InvocationId` created by `Registry::invoke`,
  passed to the policy and available as `cx.invocation_id()`; it would also
  link audit records to approvals and job events.

### F4. Target resolution is synchronous and gets no services (open)

- **Where:** `ApprovalPolicy::check(&self, caller, spec, input)`.
- **Workaround:** `QuarryPolicy` holds its own `Arc<WorkspaceHandle>` (the
  same value the actions get as a service) and reads connection and query
  files from disk inside a sync call. Anything that needs I/O to resolve
  (asking the server whether a role is a superuser, a remote saved query)
  is impossible.
- **Kernel should offer:** resolution as a separate, async, per-action hook
  with access to `Services`, e.g. `Action::resolve_target(&self, cx: &ResolveContext, input) -> BoxFuture<Result<Option<ResolvedTarget>, ActionError>>`,
  run by the pipeline before the policy. The policy then decides on
  `(caller, spec, target)` and never parses inputs itself. That also
  removes `workspace.open`-specific code from `InteractivePolicy`.

## Policy engine (S5)

### F5. The rule engine can't be reused (open, wave 2 S5)

- **Where:** `policy/` (`PolicyService`, `PolicyRule`, `CompiledRule`,
  `RuleSource`), `action/policy.rs` (`InteractivePolicy`).
- **What's HTTP-/Dispatcher-shaped:** rule conditions are `host`,
  `environment`, method classes; `PolicyService::check` resolves
  `RequestTarget`s from `request.send` inputs and Dispatcher workspaces
  (`state::Workspaces`, `CaptureStore`); `workspace_open_check` and
  `KnownWorkspaces` are Dispatcher's; the workspace rule file is
  `dispatcher.policy.toml`; `policy.*` actions edit Dispatcher's file.
- **Workaround:** `QuarryPolicy` is a hand-written `ApprovalPolicy` with
  fixed rules (prod asks every time; reads allowed; write/DDL ask with a
  session grant per connection and kind; unknown asks every time). There is
  no `policy.toml` for Quarry, no `policy.explain`, no workspace rules, no
  "stricter of user and workspace".
- **Kernel should offer:** the generic half of `policy/`: rule file parsing
  (`[[rule]]`, `id`, `caller`, `action` glob, `decision`, `note`,
  `allow_session`), first-match-wins, sources (fixed, user, built-in,
  workspace), stricter-of merging, `explain`, and file reload, with
  conditions supplied by the product:

  ```rust
  pub trait Condition: Send + Sync {
      fn key(&self) -> &'static str;                 // "host", "tags", "statement"
      fn compile(&self, value: &toml::Value) -> Result<Box<dyn Matcher>, RuleError>;
  }
  pub trait Matcher: Send + Sync {
      fn matches(&self, target: &ApprovalTarget) -> bool;
  }
  ```

  Quarry's built-in rules would then be data:

  ```toml
  [[rule]]
  id = "prod"
  caller = "agent:*"
  tags = ["prod"]
  decision = "ask"
  allow_session = false

  [[rule]]
  id = "reads"
  caller = "agent:*"
  statement = "read"
  decision = "allow"

  [[rule]]
  id = "writes"
  caller = "agent:*"
  statement = ["write", "ddl"]
  decision = "ask"          # session grant keyed by connection + kind
  ```

  The grant key (F1's `resource` plus a product-chosen suffix) should be
  part of the target, not hand-built in each policy.

### F6. Fixed rules live in product code (open)

- **Where:** `policy/mod.rs` fixed rules (`approval.*`, `secret.set`,
  `secret.delete`, `policy.add`, `policy.remove` denied to agents).
- **Workaround:** Quarry re-implements "agents never run `secret.*`".
- **Kernel should offer:** those fixed rules as kernel defaults, with the
  action ids they cover registered by the modules that own them (an
  `ActionSpec` flag such as `user_only: bool`).

### F7. `SideEffect` is per action, not per call (open)

- **Where:** `action/mod.rs`, `Action::SIDE_EFFECT`, `ActionSpec::side_effect`.
- **Why it matters:** `query.run` reads or writes depending on its SQL.
  Quarry declares it `External` and lets the policy look at the SQL, so
  anything generic that reads the spec (MCP tool annotations,
  `effect = "read"` rules, the palette) treats `SELECT 1` as external.
  `External` also mixes "leaves the machine" with "changes something":
  `connection.test` and `schema.describe` reach a server but change
  nothing; Quarry calls them `Read`.
- **Kernel should offer:** keep the static value as the upper bound, and
  add a per-call refinement (`Action::effect_of(&Input) -> SideEffect`, or
  an effect field on the resolved target) that rules match on. Consider
  splitting reach (`local`/`network`) from mutation (`read`/`write`).

### F8. Policy helpers sit in the HTTP module (resolved in #91)

`caller_label`, `harness_name`, `sanitize` and `effect_word` are in
`windlass_core::text`; Quarry imports them from there. `caller_text` stayed
in Dispatcher (Quarry no longer needs it).

Original finding:

- **Where:** `dispatcher_core::policy::{caller_label, caller_text, sanitize, harness_name}`.
- **Workaround:** none needed (they are public and generic), but Quarry
  imports them from the module that also holds `RequestTarget` and host
  patterns.
- **Kernel should offer:** them in `windlass_core::action` (S2 already
  plans this).

### F9. `ApprovalPolicy::policy_service` names a Dispatcher type (resolved in #91)

Replaced by `ApprovalPolicy::shared_services() -> Services`.

Original finding:

- **Where:** `action/policy.rs`, `fn policy_service(&self) -> Option<Arc<PolicyService>>`;
  `RegistryBuilder::policy` installs it as a service.
- **Workaround:** Quarry leaves the default `None`.
- **Kernel should offer:** the hook typed on the kernel rule engine (F5), or
  removed from the trait.

### F10. Four ways to ask (open)

- **Where:** `Decision::{Ask, AskScoped, AskWith}`.
- **Workaround:** Quarry uses `AskWith` only.
- **Kernel should offer:** one `Ask(AskRequest)`; keep the others as
  constructors.

## Identity and product words

### F11. Approval messages name Dispatcher (resolved in #91)

`NO_RESPONDER_MESSAGE`, `APPROVAL_HINT`, `NO_RESPONDER_REASON` and
`NO_RESPONDER_ADVICE` are `Product` constants; Quarry's say to run the
command in the user's own terminal. Quarry still installs no broker in
embedded mode (an `ask` is `approval_required`, exit 3), which keeps the
CLI's behavior; with the constants it could now use `BrokerMode::NoResponder`.

Original finding:

- **Where:** `action/approval.rs`: `NO_RESPONDER_MESSAGE` ("approve it in
  the Dispatcher app or with `dispatch approvals`"), `APPROVAL_HINT`,
  `BROWSER_EXTENSION_CLIENT`, `CONSENT_RULE`.
- **Workaround:** Quarry installs no `ApprovalBroker` in embedded mode, so
  an `ask` fails with `approval_required` (whose message is the prompt),
  and `quarry` appends its own "ask the user to run it in their terminal"
  and exits 3. With a `NoResponder` broker the agent would be told to open
  the Dispatcher app.
- **Kernel should offer:** these strings from `AppIdentity` (display name,
  CLI name); the browser-extension and consent constants stay in
  Dispatcher.

### F12. Secret keys and stores carry Dispatcher's names (resolved in the kernel by W2-F)

- **Resolved:** `SecretKey::service_in(app)` replaces the hard-coded
  `dispatcher:` prefix (Quarry's keychain copy uses `service_in("quarry")`);
  `Product::SECRET_ENV_PREFIX` scopes forwarded caller variables (Quarry:
  `QUARRY_SECRET_`).
- **Done (W2-F, `quarry/on-kernel`):** `SecretKey.scope` (Quarry's
  `"connections"`), `EnvSecretStore<P>` and `windlass-keychain`; Quarry's
  copies are gone.

Original finding:

- **Where:** `secrets.rs`:
  - `SecretKey { workspace_id, environment, name }`: `environment` is a
    Dispatcher concept. Quarry stores passwords under
    `environment = "connections"`.
  - `SecretKey::service()` returns `dispatcher:<workspace_id>`. A keychain
    store built on it would file Quarry's passwords under Dispatcher's name.
  - `EnvSecretStore::PREFIX` is `DISPATCHER_SECRET_`; `CallerSecretEnv`
    forwards `DISPATCHER_SECRET_*`; `ActionContext::secret_store()` applies
    that forwarding.
  - `KeychainSecretStore` is in `dispatcher-host`, which Quarry may not use.
- **Workaround:** `quarry_core::secrets::EnvPasswords`
  (`QUARRY_SECRET_<CONNECTION>`), and `quarry-cli/src/keychain.rs`: a copy
  of the host's keychain store (about 150 lines) that builds the service
  name `quarry:<workspace id>` itself. Actions read the raw
  `Arc<dyn SecretStore>` service, not `cx.secret_store()`.
- **Kernel should offer:** `SecretKey { namespace, scope, name }` with the
  service prefix and env prefix from `AppIdentity`; the keychain store in the
  kernel (a `keychain` feature, per-OS deps as today); caller env forwarding
  keyed by the identity's prefix. Dispatcher's keys must map to the same
  keychain entries as today.

### F13. Audit: the file sink is in the host, redaction knows Dispatcher's actions (resolved in the kernel by W2-F)

- **Resolved:** the kernel's `redact_action_input` no longer knows
  Dispatcher's import actions; a product masks free text through
  `Product::redact_input` (used for approvals).
- **Done (W2-F, `quarry/on-kernel`):** `FileAudit` is in the kernel with a
  per-action hook; Quarry masks SQL literals with it.

Original finding:

- **Where:** `dispatcher-host/src/audit.rs` (`FileAudit`, rotation,
  `state_dir()` = `<state>/dispatcher`); `action/redact.rs`
  (`redact_action_input` special-cases `import.curl`, `request.from_curl`,
  `import.har`, `import.http`; `SENSITIVE_ACTION_PREFIXES = ["secret."]`).
- **Workaround:** `quarry_core::audit::JsonlAudit` (append-only, no
  rotation, records every caller). Quarry named its password action
  `secret.set` partly so the kernel masks its whole input. SQL is audited
  verbatim, so `ALTER ROLE app PASSWORD '...'` lands in the log.
- **Kernel should offer:** `FileAudit` in the kernel with the path from
  `AppIdentity`; a per-action redaction hook (`Action::redact(&Value) ->
  Value`, default: the key rules) so Dispatcher's cURL masking and Quarry's
  SQL literal masking live with their actions.

### F14. Agent-caller detection and CLI conventions live in `dispatcher-cli` (resolved in the kernel by W2-F)

- **Where:** `dispatcher-cli/src/agent_caller.rs` (`detect`,
  `DETECTION_VARS`, `DISPATCHER_CALLER`), `exit.rs` (exit codes),
  `commands/call.rs` (error-to-exit mapping).
- **Workaround:** copied into `quarry-cli` (`QUARRY_CALLER`), about 200
  lines. Two copies of the harness list will drift.
- **Kernel should offer:** detection in the kernel, parameterized by the
  identity's env prefix (`<PREFIX>_CALLER`); a small `windlass-cli` helper
  crate for exit codes, `call`, `actions list` and JSON error output.

### F15. Events have no product extension point (S4) (resolved in #91)

`Product::Event` is the bus's item type (`From<windlass_core::events::Event>`),
and handlers reach it with `cx.event_bus::<E>()`. Quarry's `QuarryEvent`
is `untagged` over the kernel's events and its own `DomainEvent`
(`{"type": "query_finished", ...}`), so kernel events keep their wire
format; `query.run` emits `QueryFinished` (tested).

Original finding:

- **Where:** `events.rs`, `Event` mixes kernel and Dispatcher variants.
- **Workaround:** Quarry emits no domain events. A results grid or schema
  browser will want `QueryFinished { connection, kind, rows }` or
  `ConnectionsChanged`.
- **Kernel should offer:** S4 as planned: kernel variants plus a product
  variant (`Product { kind: String, payload: Value }` or a generic
  parameter).

## Smaller things

- **F16 (resolved in W2-F: `shared_policy`, `shared_audit`). Builder takes trait objects by value.** `RegistryBuilder::policy`
  and `::audit` take `impl Trait`; sharing one sink between the registry and
  the host needs a newtype (`SharedAudit` in Quarry, `SharedAudit` and
  `SharedPolicy` in dispatcher-host). Accept `Arc<dyn …>` too.
- **F17 (partly resolved). Error code docs speak HTTP/Dispatcher.**
  `ErrorCode::Internal` now says "inside the app"; `Conflict` still documents
  `details.current_revision` (workspace revisions). Quarry uses `Conflict`
  for "changed since approval" without that field. Make the docs generic,
  or add a code for it.
- **F18 (resolved in #91). `Caller::Cli` documented "the `dispatch` CLI"** and
  `caller_label` says "(via the CLI)". Fine for Quarry, but the docs should
  say "the product's CLI".

## On the kernel's daemon and MCP crates (W2-D)

`quarry-daemon` holds Quarry's `AppIdentity` (`QUARRY`: socket
`quarry.sock` in the `quarry` directory, so `quarry.lock` and
`quarry.log`; `QUARRY_*` variables; keychain service and MCP server name
`quarry`), a `DaemonApp` and an `McpProduct`. What fit well: `AppIdentity`
needed only `with_socket_file`; `DaemonApp` is three methods for a product
with no background work (`registry`, `backend`, and nothing else), and
`RegistryBackend` was enough as the served backend; `windlass_daemon::run`
gave lock, socket, idle exit, job GC and the responder probe for free;
`replace_if_outdated`, `connect_or_spawn_with` and `BuildInfo::current_for`
made upgrades a few lines; `McpServer`, `PerClientBackend`, `ToolCatalog`
and `serve_stdio` made `quarry mcp` (proxy and embedded) about 60 lines.
No `windlass-*` code changed.

### F19. The `approval.*` actions live in `dispatcher-core` (resolved in the kernel, W2-G)

- **Where:** `dispatcher-core/src/actions/approval.rs` (`approval.list`,
  `.respond`, `.grants`, `.revoke`); the broker they drive is the kernel's.
- **Workaround:** `quarry_core::approvals`, a copy (about 200 lines), and a
  `QuarryPolicy` rule denying `approval.*` to agents (F6 again).
- **Kernel should offer:** the four actions in `windlass-core`, registered
  by a `register_approvals(builder)` helper (Dispatcher keeps its schema
  texts through `register_adjusted`), plus "agents never call `approval.*`"
  as a fixed kernel rule.

### F20. The CLI's daemon plumbing lives in `dispatcher-cli` (resolved in the kernel, W2-G)

- **Where:** `dispatcher-cli/src/backend.rs` (`open_backend`: Auto /
  `--daemon` / `--no-daemon` / `$CI`, the outdated-but-busy fallback,
  `ForwardSecretEnv`), `daemon_spawn.rs` (`spawn_daemon`, `connect`,
  `connect_or_start`, `check_build`, `local_build`), `commands/daemon.rs`
  (`run|start|stop|status`, `--idle-timeout`), `commands/approvals.rs`
  (`list|watch|allow|deny|grants|revoke`, the watch console),
  `commands/mcp.rs` (the stdio proxy's `Connect` closure), and
  `agent_caller.rs` (`AgentCliBackend`: the "waiting for approval" notice
  and the unanswerable-approval exit 3).
- **Workaround:** simplified copies in `quarry-cli` (`backend.rs`,
  `commands/{daemon,approvals,mcp}.rs`, `Ctx::invoke`'s waiting notice,
  `exit::code_for_error`), about 900 lines. Everything product-specific in
  them is the identity, the binary name in messages, and the event type.
- **Kernel should offer:** a `windlass-cli` crate (with F14's agent
  detection and exit codes), generic over the product's event type and
  taking its `AppIdentity` and CLI name: `open_backend`, the spawn and
  connect helpers, and clap `Args`/`run` for `daemon`, `approvals` and `mcp`
  that a product flattens into its own CLI.

### F21. `mcp config --apply` can't be reused (resolved in the kernel, W2-G)

- **Where:** `dispatcher-cli/src/commands/{mcp_config,harness,edit}.rs`:
  per-client config paths and formats, the JSON/TOML merge with a diff,
  `claude mcp add`, `--project`. They take the server name
  (`SERVER_NAME = "dispatcher"`), Dispatcher's `ToolGroups` and
  `dispatch`'s binary path as constants.
- **Workaround:** `quarry mcp config --client claude-code|codex|cursor|vscode`
  prints a snippet; nothing is written, there is no `--apply`, and no
  `quarry setup`.
- **Kernel should offer:** the harness table and the merge in
  `windlass-cli` (F20), parameterized by the server name (the identity's
  `mcp_server_name`), the command line and the tool-group parser.

### F22. A workspace per call is not a kernel concept (resolved in the kernel, W2-G)

- **Why it matters:** one daemon serves every workspace of the user.
  Dispatcher keeps open workspaces in daemon state (`workspace.open`, ids);
  Quarry's actions read the workspace from disk on every call and had
  nothing to say which one.
- **Workaround:** every workspace-scoped action takes an optional
  `workspace` (an absolute path); `quarry_daemon::CallDefaults`, a
  `Backend` wrapper, fills it in from the CLI's (or `quarry mcp`'s)
  directory; the daemon's handle has no default (`named_only`), so a call
  without one fails with "no workspace given"; the MCP tool schemas hide
  the argument (F23). The policy resolves its target in the same named
  workspace.
- **Kernel should offer:** a per-connection or per-invocation context the
  client sets once (for example `ClientInfo::root` in the handshake, read
  as `cx.client_root()`), so a product doesn't add the same field to every
  schema and every proxy doesn't rewrite inputs.

### F23. Hidden MCP arguments are listed per tool (resolved in the kernel, W2-G)

`ToolCatalog::hidden_arguments` is `(tool, argument)` pairs; hiding
`workspace` took ten pairs. A wildcard tool (`("*", "workspace")`) would
do.

### F24. The no-responder timeout can't be set from outside (resolved in the kernel, W2-G)

`ApprovalBroker::with_no_responder_timeout` must be called before the
broker is shared, and nothing reads it from the environment, so Quarry's
tests of "nobody is watching" wait the default 5 seconds. A
`<PREFIX>_TEST_NO_RESPONDER_MS` in debug builds (like the test build id)
would keep them fast.

### F25. MCP over HTTP isn't offered (resolved in the kernel, W2-G)

The token-file helpers (`load_or_create_token`, `mcp_token_path`) are
still in `dispatcher-daemon`, as the plan notes for W2-A; Quarry serves MCP
over stdio only. Once they move, a `DaemonApp::spawn_tasks` running
`windlass_mcp::http::serve` is all Quarry needs.

### F26. Named workspaces were unchecked (fixed in Quarry; kernel later)

- **The hole:** a call could name any directory with a `quarry.toml`. An
  agent that wrote its own workspace (a copy of the user's `quarry.toml`:
  same id, so the same keychain passwords, with an untagged connection to
  the production database) got around the `prod` rule. In-process `-w`
  had the same hole; the daemon made it easier.
- **Fix (`quarry_core::known`):** a user-owned list of approved
  workspaces, `(id, canonical root)` pairs in
  `<config dir>/quarry/workspaces.json` (`$QUARRY_WORKSPACES_FILE`),
  outside every workspace. Agents and MCP clients may only touch a
  workspace whose id *and* location match an entry: the policy denies
  anything else with "ask the user to run `quarry workspace add <path>`",
  and every action checks again when it opens the workspace (it may have
  appeared or changed since the policy looked). Passwords are only read
  after that check, so a copy elsewhere (same id, other place) unlocks
  nothing, and a different `quarry.toml` in an approved place (other id)
  is refused. Entries are added only by the user's own clients:
  `workspace.init` (`quarry init`) and the user-only `workspace.add`
  (`quarry workspace add`), which the policy denies to agents and MCP
  hides. Keychain entries are unchanged (still keyed by id).
- **Still out of reach:** an agent with write access to the user's files
  can edit an approved workspace's connection files (drop a `prod` tag) or
  the list itself. That is a file-permission boundary, not Quarry's; a
  read-only database role (README) is the defense.
- **Kernel should offer:** Dispatcher has the same mechanism
  (`KnownWorkspaces`, `workspace_open_check`) in its own crates. A kernel
  "known roots" service (a file under the identity's config dir, user-only
  add, `(id, canonical path)` matching, and a hook the registry runs for
  non-user callers before a handler opens a root) would serve both, and
  could bind `SecretKey` to the approved root instead of the id alone.

## Migration: Quarry's copies and the kernel pieces that replaced them (done)

W2-F moved the batteries into the kernel; `quarry/on-kernel` deleted
Quarry's copies:

| Quarry copy (deleted) | Now | Notes |
|---|---|---|
| `quarry_core::secrets::EnvPasswords` | `quarry_core::secrets::EnvSecretStore` = `windlass_core::secrets::EnvSecretStore<Quarry>` | Same `QUARRY_SECRET_<CONNECTION>` names (tested). |
| `quarry-cli/src/keychain.rs` | `windlass_keychain::KeychainSecretStore::platform(QUARRY.keychain_service)` + `secret_chain` | Same `quarry:<workspace id>` / `connections/<name>` items (tested with the mock store). |
| `quarry_core::audit::JsonlAudit` | `quarry_core::audit::file_audit(path)`: `FileAudit` with `Quarry::redact_input` and `redact_action` for `query.run`, `query.explain`, `query.save` and `policy.test` | SQL string and number literals become `?` (tokenized with `sqlparser`; SQL that doesn't tokenize is cut at its first quote). Rotation now happens before a line would pass 10 MB (it was: once the file reached it); write errors go to `tracing`. |
| `SharedAudit` newtype | `RegistryBuilder::shared_audit` | |
| `quarry-cli/src/agent_caller.rs` | `windlass_cli::AgentDetector::for_identity(&QUARRY)` | Same harness list. |
| `quarry-cli/src/exit.rs` | `windlass_cli::{Code, Exit, code_of, code_for}` + `commands::code_for_error` | `ApprovalRequired` and `is_unanswerable::<Quarry>` map to `Code::APPROVAL_NEEDED` (3). |
| `Ctx::user_only` text | `windlass_cli::user_only(detection, "quarry", command)` | The refusal now says "run `<command>`" and "a secret value". |
| `QuarryPolicy::check_with_target` | the engine, resolvers and `decide` (above) | |

## Round 2: the kernel pieces for F19–F26, and the Quarry copies they replace (done)

Branch `windlass/kernel-round-2` (W2-G) added these to the kernel without
touching `crates/quarry-*`; `quarry/round-2` migrated Quarry (results
after the table). The plan was:

| Quarry copy | Replace with | Notes |
|---|---|---|
| `quarry_core::approvals` (the four `approval.*` actions) | `windlass_core::action::register_approval_actions(&mut builder)` | Same ids, inputs and outputs. The kernel's descriptions are Dispatcher's (generic); use `register_approval_actions_adjusted` to keep Quarry's texts. The no-broker error is `Product::NO_BROKER_MESSAGE` (override it with Quarry's "approvals live in the daemon (`quarry daemon start`) ..."). |
| The `fixed:approvals` rule in `policy/fixed.toml` | Keep it: the registry also denies `approval.*` to every non-user caller whatever the policy says (`"<caller label> cannot run <id>: approvals are answered by the user only"`), but Quarry's fixed rule decides first, with its own note | Nothing to migrate; the kernel check is a backstop. |
| `quarry-cli/src/backend.rs` (Auto/`--daemon`/`--no-daemon`/`$CI`, connect, spawn, build check) | A `CliApp` (`CliApp::new(QUARRY, "quarry", VERSION)` plus texts) and `windlass_cli::backend::open_backend::<Quarry>(app, mode, socket, spawn, busy, embedded)` | The daemon connection is wrapped in `ForwardSecretEnv` (`QUARRY_SECRET_*`) and, for agents, `AgentCliBackend`. `CallDefaults` stays until F22 below replaces it. `windlass_cli::spawn::{connect, connect_or_start(_as), check_build, spawn_daemon, local_build}` for the rest. |
| `quarry-cli/src/commands/daemon.rs` (start/stop/status) | `windlass_cli::daemon::{start, stop, restart, status}::<QuarryEvent>(app, socket, ...)`, `IdleTimeout`, `test_exit_gate` | `daemon run` stays Quarry's. Output follows Dispatcher's (`started daemon (pid N) on ...`, `not running`, exit 3); update Quarry's test expectations where they pin its own wording. |
| `quarry-cli/src/commands/approvals.rs` | `windlass_cli::approvals::run::<QuarryEvent>(app, socket, &ApprovalsCommand::...)`, `watch_in_rex` | `CliApp::approvals_not_running` is the not-running line. The table, prompt and answers are Dispatcher's format. |
| `Ctx::invoke`'s waiting notice and `exit::code_for_error`'s unanswerable branch | `AgentCliBackend` (from `open_backend`) and `windlass_cli::agent::approval_was_unanswerable()` → `Code::APPROVAL_NEEDED` | The notice text is `CliApp::waiting_notice` plus ` (asked by <rule>: <reason>)` (Quarry's printed the approval id; its daemon test checks only `waiting for the user's approval`). |
| `quarry-cli/src/commands/mcp.rs`'s stdio proxy `Connect` | `windlass_cli::spawn::connect_or_start_as(app, socket, spawn, ClientInfo::new(name, ClientKind::Mcp, v).with_reconnects(true).with_root(Some(cwd)))` | With the root set, `CallDefaults::workspace` isn't needed. |
| `quarry mcp config` snippets (`snippet`, `stdio_args`) | `windlass_cli::mcp_config::{Transport::stdio_with, snippet, plan_apply}` and `windlass_cli::edit::execute` | Gives Quarry `--apply` (diff, then merge or `claude mcp add`) and `--project`. The server name is `QUARRY.mcp_server_name`. `quarry setup` can use `windlass_cli::harness::{detect, found_line}`. |
| `quarry_daemon::CallDefaults` filling `workspace` into every input | `ClientInfo::with_root` on each connection (CLI: the `-w` dir or cwd; `quarry mcp`: its cwd), read with `ActionContext::client_root` / `ResolveContext::client_root` | Additive wire field: an old daemon ignores it, so ship the daemon side first or keep the input field as a fallback for one release. |
| `hidden_arguments` built from `WORKSPACE_ACTIONS` (ten pairs) | `vec![("*".into(), "workspace".into())]` | Or drop the argument once F22 is migrated. |
| Tests waiting the default 5 s for "nobody is watching" | `QUARRY_TEST_NO_RESPONDER_MS=200` on the test daemon (debug builds), or `DaemonConfig::no_responder_timeout` | |
| (nothing yet) MCP over HTTP | `windlass_mcp::http_token::bind(&McpHttpConfig::new(addr, socket))` in `DaemonApp::start`, then `windlass_mcp::http::serve` in `spawn_tasks` | As `dispatcher-daemon` does. |
| `quarry_core::known` (`KnownWorkspaces`: file, `add`, `check`) | `windlass_core::known_roots::KnownRoots::file(path)` (re-read on every call, like Quarry's), `add(caller, root, id)` (refuses agents), `check_caller(caller, root, id, how)` | Keep Quarry's path (`<config dir>/quarry/workspaces.json`, `$QUARRY_WORKSPACES_FILE`) by passing it, or move to `QUARRY.known_roots_path()` (`$QUARRY_KNOWN_ROOTS`, `known-roots.json`). The kernel writes `{"root", "id"}` per entry, sorted by root, without a trailing newline; it reads Quarry's `{"id", "root"}` files as they are. Its denial says "root" where Quarry's said "workspace": keep Quarry's wording by matching on `check` instead. |

What `quarry/round-2` did, row by row:

- **Approval actions:** `quarry_core::approvals` is now four type aliases
  (`ListApprovals = kernel::ListApprovals<Quarry>`, ...) and a `register`
  that keeps Quarry's descriptions; `Quarry::NO_BROKER_MESSAGE` keeps
  "approvals live in the daemon (`quarry daemon start`) ...". The
  `fixed:approvals` rule stays and decides first.
- **Known workspaces:** `KnownWorkspaces` wraps `KnownRoots::file` at the
  same path (`<config dir>/quarry/workspaces.json`,
  `$QUARRY_WORKSPACES_FILE`); old files are read as they are (tested), new
  ones are written sorted by root without a trailing newline. `check`
  matches on `KnownRoots::check` to keep Quarry's denial words;
  `workspace.add` uses `KnownRoots::add` (refuses agents).
- **CLI wiring:** `quarry-cli/src/backend.rs` is a `CliApp` plus `open`
  (F30); `daemon start|stop|restart|status` and `approvals ...` are the
  kernel's (`approvals watch --rex` came with it); the waiting notice and
  "nobody answered" come from `AgentCliBackend`;
  `approval_was_unanswerable()` gives exit 3.
- **Client root:** the CLI (daemon connections) and `quarry mcp` send the
  workspace as `ClientInfo::root`; actions and resolvers read
  `client_root()` after an input's own `workspace`, before the registry's
  default. `CallDefaults` is gone. The input field stays (an override, and
  MCP HTTP's only way, F31).
- **Hidden arguments:** one `("*", "workspace")` (stdio only).
- **No-responder timeout:** the daemon tests set
  `QUARRY_TEST_NO_RESPONDER_MS=200`; "nobody is watching" no longer waits
  5 s.
- **New:** `quarry mcp config --client ... --apply [--project] [--yes]`
  (claude-code, codex, grok, cursor, vscode, claude-desktop, generic;
  `--http`), `quarry setup [--yes|--print] [--project]`, and `quarry
  daemon run --mcp-http [ADDR]` (default `127.0.0.1:7378`, token in
  `mcp-token` next to the socket, origin guard, pinned against
  replacement, no idle exit).

Output that changed with the shared code: `daemon status` (the kernel's
fields: `exe`, `workspaces`, uptime as `4m 5s`, no `log` line), `approvals
list` (an `INPUT` column with the redacted input instead of `WHAT`),
`approvals grants` (the scope in parentheses), `approvals allow|deny`
(text only, no `--json` output), the other-build warning (adds "`quarry
daemon status` shows more"), the watch prompt, the waiting notice
(`... in `quarry approvals watch` (asked by <rule>: <reason>)` instead of
the approval id), the `mcp config` snippets (`claude mcp add --scope user
quarry -- ...`, hints on stderr), and in-process user calls' caller
(`quarry-cli/<pid>` instead of `quarry:<pid>`, in the audit log).

Not done in the kernel: Quarry's `connection.*` and `query.*` actions
still check the known list themselves when they open a workspace; a
registry hook that runs `check_caller` for non-user callers before a
handler opens a root (F26's last idea) and binding `SecretKey` to the
approved root are left for later.

## Deferred in the spike (not kernel friction)

- ~~`quarry setup`~~: done in `quarry/round-2` (`windlass_cli::harness`, `mcp_config`).
- MySQL.

Closed after the spike (`quarry/hardening`):

- **Postgres is tested in CI**: the `quarry (postgres)` job runs the
  quarry tests against a `postgres:17` service container. Not a required
  check.
- **Row limits are server-side.** Postgres reads run each statement in the
  read-only transaction through `DECLARE ... NO SCROLL CURSOR` and `FETCH
  FORWARD <left + 1>`; SQLite stops stepping when the stream is dropped.
  Writes (`INSERT ... RETURNING`) still read the stream and close the
  connection at the limit.
- **Side-effecting functions** (`pg_terminate_backend`, `set_config`,
  `lo_export`, `dblink`, `nextval`, `setval`, advisory locks, ...) make a
  statement `unknown` (`classify::DANGEROUS_FUNCTIONS`). Functions in user
  schemas can't be listed: the read-only transaction, the policy and a
  read-only database role (README) are the defense.
- **SQLite's interrupt** covers `query.explain` and `schema.describe` too.
- **The audit log rotates** at 10 MB, keeping three files.
- **`query.save`, `query.list`, `connection.add`** exist.

## Kernel notes from the hardening pass

- **F7 again:** a `SELECT` that calls `setval` is a write the static
  `SideEffect` can't express; Quarry's classifier returns `unknown` and
  the policy asks. A per-call effect on the resolved target would let MCP
  annotations say so.
- **F4/F5 again (resolved in `quarry/on-kernel`):** the prompts of
  `query.save` and `connection.add` are built by the resolver
  (`CallTarget::summary`), not by the policy.
- **F13 again (resolved in `quarry/on-kernel`):** the rotation copy is
  gone; SQL literals are masked.
