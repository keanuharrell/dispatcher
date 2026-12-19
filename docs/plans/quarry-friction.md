# Quarry spike: where the kernel felt HTTP- or Dispatcher-shaped

Status: **findings from workstream W1-D, December 2026.** Input for seams
S1 (approval target) and S5 (policy engine) in
[`windlass.md`](windlass.md), and for the identity work.

Quarry (`crates/quarry-core`, `crates/quarry-cli`) is a database client
built only on the public API of `dispatcher-core`, without changing any
`dispatcher-*` crate. This file lists every place that API got in the way:
the file and type, what Quarry did instead, and what the kernel should
offer. Items are ordered by how much they decide the kernel's shape.

What fit well, for the record: the `Action` trait, `ActionSpec` schemas,
`RegistryBuilder::register`, the `Services` type map, `ActionError` codes,
`Caller` (including `AgentCli`), `GrantScope::Key` and the invoke pipeline
(validate, policy, broker, handler, audit). Quarry's eight actions needed no
workaround there, and the approval broker worked unchanged in a test that
waits on a real `ask`.

## Approval target (S1)

### F1. `ApprovalContext::request` is an HTTP request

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

### F2. The policy can't hand its target to the handler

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

### F3. No invocation id

- **Where:** `Invocation`, `ActionContext`, `ApprovalPolicy::check`.
- **Workaround:** the ledger key above, built from caller and input.
- **Kernel should offer:** an `InvocationId` created by `Registry::invoke`,
  passed to the policy and available as `cx.invocation_id()`; it would also
  link audit records to approvals and job events.

### F4. Target resolution is synchronous and gets no services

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

### F5. The rule engine can't be reused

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

### F6. Fixed rules live in product code

- **Where:** `policy/mod.rs` fixed rules (`approval.*`, `secret.set`,
  `secret.delete`, `policy.add`, `policy.remove` denied to agents).
- **Workaround:** Quarry re-implements "agents never run `secret.*`".
- **Kernel should offer:** those fixed rules as kernel defaults, with the
  action ids they cover registered by the modules that own them (an
  `ActionSpec` flag such as `user_only: bool`).

### F7. `SideEffect` is per action, not per call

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

### F8. Policy helpers sit in the HTTP module

- **Where:** `dispatcher_core::policy::{caller_label, caller_text, sanitize, harness_name}`.
- **Workaround:** none needed (they are public and generic), but Quarry
  imports them from the module that also holds `RequestTarget` and host
  patterns.
- **Kernel should offer:** them in `windlass_core::action` (S2 already
  plans this).

### F9. `ApprovalPolicy::policy_service` names a Dispatcher type

- **Where:** `action/policy.rs`, `fn policy_service(&self) -> Option<Arc<PolicyService>>`;
  `RegistryBuilder::policy` installs it as a service.
- **Workaround:** Quarry leaves the default `None`.
- **Kernel should offer:** the hook typed on the kernel rule engine (F5), or
  removed from the trait.

### F10. Four ways to ask

- **Where:** `Decision::{Ask, AskScoped, AskWith}`.
- **Workaround:** Quarry uses `AskWith` only.
- **Kernel should offer:** one `Ask(AskRequest)`; keep the others as
  constructors.

## Identity and product words

### F11. Approval messages name Dispatcher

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

### F12. Secret keys and stores carry Dispatcher's names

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
  (`QUARRY_PASSWORD_<CONNECTION>`), and `quarry-cli/src/keychain.rs`: a copy
  of the host's keychain store (about 150 lines) that builds the service
  name `quarry:<workspace id>` itself. Actions read the raw
  `Arc<dyn SecretStore>` service, not `cx.secret_store()`.
- **Kernel should offer:** `SecretKey { namespace, scope, name }` with the
  service prefix and env prefix from `AppIdentity`; the keychain store in the
  kernel (a `keychain` feature, per-OS deps as today); caller env forwarding
  keyed by the identity's prefix. Dispatcher's keys must map to the same
  keychain entries as today.

### F13. Audit: the file sink is in the host, redaction knows Dispatcher's actions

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

### F14. Agent-caller detection and CLI conventions live in `dispatcher-cli`

- **Where:** `dispatcher-cli/src/agent_caller.rs` (`detect`,
  `DETECTION_VARS`, `DISPATCHER_CALLER`), `exit.rs` (exit codes),
  `commands/call.rs` (error-to-exit mapping).
- **Workaround:** copied into `quarry-cli` (`QUARRY_CALLER`), about 200
  lines. Two copies of the harness list will drift.
- **Kernel should offer:** detection in the kernel, parameterized by the
  identity's env prefix (`<PREFIX>_CALLER`); a small `windlass-cli` helper
  crate for exit codes, `call`, `actions list` and JSON error output.

### F15. Events have no product extension point (S4)

- **Where:** `events.rs`, `Event` mixes kernel and Dispatcher variants.
- **Workaround:** Quarry emits no domain events. A results grid or schema
  browser will want `QueryFinished { connection, kind, rows }` or
  `ConnectionsChanged`.
- **Kernel should offer:** S4 as planned: kernel variants plus a product
  variant (`Product { kind: String, payload: Value }` or a generic
  parameter).

## Smaller things

- **F16. Builder takes trait objects by value.** `RegistryBuilder::policy`
  and `::audit` take `impl Trait`; sharing one sink between the registry and
  the host needs a newtype (`SharedAudit` in Quarry, `SharedAudit` and
  `SharedPolicy` in dispatcher-host). Accept `Arc<dyn …>` too.
- **F17. Error code docs speak HTTP/Dispatcher.** `ErrorCode::Internal`
  says "inside Dispatcher"; `Conflict` documents
  `details.current_revision` (workspace revisions). Quarry uses `Conflict`
  for "changed since approval" without that field. Make the docs generic,
  or add a code for it.
- **F18. `Caller::Cli` documents "the `dispatch` CLI"** and
  `caller_label` says "(via the CLI)". Fine for Quarry, but the docs should
  say "the product's CLI".

## Deferred in the spike (not kernel friction)

- Daemon, MCP (`quarry mcp`), interactive approvals (`quarry approvals`):
  wave 2. Until then an agent's `ask` exits 3.
- `query.save`, `query.list`, `connection.add`; MySQL.
- Postgres row limits are client-side: the server still sends every row
  of a large result until the connection closes. A cursor or a wrapping
  `LIMIT` would fix it.
- Read-only transactions don't stop side-effecting functions that aren't
  writes (`pg_terminate_backend`, `pg_cancel_backend`, `dblink`). The
  classifier treats any `SELECT` as a read; a function allowlist or a
  dedicated read-only role is the real fix.
- SQLite interrupts long statements on `query.run` only (progress handler);
  `schema.describe` and `query.explain` rely on the client-side timeout.
- The Postgres tests are written but were not run in the spike's
  environment (no server); they skip unless `QUARRY_TEST_POSTGRES_URL` is
  set. A CI service container is wave 3.
