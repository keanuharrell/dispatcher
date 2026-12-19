# Quarry spike: where the kernel felt HTTP- or Dispatcher-shaped

Status: **findings from workstream W1-D, December 2026, updated after
W1-A (#91) extracted `windlass-core` and W2-B moved the policy engine.** Input for seams S1 (approval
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
| F5 reusable rule engine | **Resolved (W2-B)**: `windlass_core::policy` (`PolicyEngine<R: Rule>`, pluggable `Condition`s) |
| F6 fixed rules in the kernel | Partly (W2-B): the engine has a fixed-rule tier the product fills; no `user_only` spec flag yet |
| F7 per-call side effect | **Resolved (W2-B)**: `ApprovalTarget::with_effect`; the policy and the audit get the stronger of declared and per-call |
| F8 text helpers | **Resolved**: `windlass_core::text` |
| F9 `policy_service` hook | **Resolved**: `ApprovalPolicy::shared_services` |
| F10 four ways to ask | **Resolved (W2-B)**: one `Ask` (`Ask::new`/`scoped`/`with_scope`/`with_context`, `Decision::into_ask`) and one broker entry (`ApprovalBroker::ask_for`); `Decision::Ask`/`AskScoped` and `ask`/`ask_scoped`/`ask_with` remain as wrappers |
| F11 approval messages | **Resolved**: `Product` constants (`CONSENT_RULE` stays in the kernel, generic enough) |
| F12 secrets naming and stores | **Resolved in the kernel** (W2-F): `EnvSecretStore<P>`, `windlass-keychain`, `SecretKey.scope`; Quarry not migrated yet (see "Migration") |
| F13 audit sink and redaction | **Resolved in the kernel** (W2-F): `windlass_core::file_audit::FileAudit` with rotation and per-action redaction; Quarry not migrated yet |
| F14 agent detection, CLI helpers | **Resolved in the kernel** (W2-F): `windlass-cli`; Quarry not migrated yet |
| F15 product events | **Resolved**: `Product::Event`, `cx.event_bus::<E>()`; Quarry emits `QueryFinished` |
| F16 builder takes trait objects by value | **Resolved** (W2-F): `RegistryBuilder::shared_policy` / `shared_audit` |
| F17 error code docs | Partly: `Internal` is generic; `Conflict` still documents `current_revision` |
| F18 `Caller::Cli` docs | **Resolved**: "the app's CLI" |

What fit well, for the record: the `Action` trait, `ActionSpec` schemas,
`RegistryBuilder::register`, the `Services` type map, `ActionError` codes,
`Caller` (including `AgentCli`), `GrantScope::Key` and the invoke pipeline
(validate, policy, broker, handler, audit). Quarry's eight actions needed no
workaround there, and the approval broker worked unchanged in a test that
waits on a real `ask`.

## Quarry on the policy engine (after W2-B)

W2-B moved the rule engine into `windlass_core::policy` and left Quarry
untouched: `QuarryPolicy` still implements `check_with_target`, which the
default `ApprovalPolicy::decide` calls. The follow-up (W2-D) is
mechanical:

1. **A rule type.** `QuarryRule` in `quarry-core`: a serde struct with
   the kernel's fields (`id`, `note`, `caller`, `action`, `effect`,
   `decision`, `allow_session`) and Quarry's own, implementing
   `windlass_core::policy::Rule` with `type Target = DbTarget`:
   - `connection` (names, `*` wildcards: `windlass_core::policy::wildcard_matches`);
   - `kind` (`read`, `write`, `ddl`, `unknown`; one or a list), matched
     against the statement kinds of the target;
   - `tags` (any of the listed tags is on the connection: `tags = ["prod"]`).

   `conditions()` returns one `Condition<DbTarget>` per key present;
   each returns `Err("<action> has no connection")` when the target is
   `None`, as Dispatcher's `host` does for actions that send nothing.
   `describe_conditions`, `write_conditions` and `id_subject` (the first
   connection, else the first tag) mirror Dispatcher's.
2. **Fixed and built-in rules as data.** Fixed: `approval.*` and
   `secret.*` writes denied to agents. Built-in, in order: `prod` (`tags =
   ["prod"]`, ask, `allow_session = false`), `reads` (`kind = "read"`,
   allow), `writes` (`kind = ["write", "ddl"]`, ask), and a final
   catch-all ask (`unknown` falls through to it). The session grant key
   stays the connection plus kind: build it in `decide` from the target, as
   `InteractivePolicy` builds `RequestTarget::grant_scope`.
3. **Resolvers instead of check_with_target.** Register a `TargetResolver`
   per action (`query.run`, `query.explain`, `query.save`,
   `connection.add`, `schema.describe`) with
   `RegistryBuilder::resolver`, or return them from
   `QuarryPolicy::resolvers`. The resolver reads the workspace through
   `ResolveContext::service` (no more `Arc<WorkspaceHandle>` inside the
   policy) and builds the `DbTarget`; prompts for `query.save` and
   `connection.add` move next to their resolvers. A statement classified
   as a write in `query.run` (declared `Read`) sets
   `ApprovalTarget::with_effect(SideEffect::Write)`, so `effect` rules,
   prompts and the audit see a write, and `query.run` can be declared
   `Read` for MCP annotations.
4. **The policy.** `QuarryPolicy` holds a `PolicyEngine<QuarryRule>`
   (`with_file(<config>/quarry/policy.toml)`, a workspace file
   `quarry.policy.toml` that only tightens) and implements `decide`:
   evaluate `Subject { caller, action, effect: spec.side_effect, target:
   target.target().and_then(|t| t.get::<DbTarget>()) }`, then turn the
   `Evaluation` into `Decision::Allow`, `Deny` or `Ask::new(prompt)
   .with_scope(..).with_context(..)`. Install the engine as a shared
   service so `policy.rules` / `policy.test` style actions can list and
   explain it.
5. **Invocation ids.** `JsonlAudit` gets `invocation_id` and `effect` in
   its lines for free (they are `AuditRecord` fields).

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
- **Still open:** `SecretKey.environment` is still Dispatcher's concept
  (Quarry uses `"connections"`); the env-variable store (`EnvSecretStore`)
  and the keychain store stayed in Dispatcher's crates, so Quarry keeps
  `EnvPasswords` (now reading `QUARRY_SECRET_<CONNECTION>`) and its keychain
  copy. The kernel should own both, parameterized by the product's
  prefixes.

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
- **Still open:** `FileAudit` is still in `dispatcher-host` (Quarry keeps
  `JsonlAudit`); the hook is per product, not per action, and audit sinks
  must call it themselves. Quarry's SQL literals are still audited verbatim.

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

## Migration: Quarry's copies and the kernel pieces that replace them

W2-F (branch `windlass/batteries`) moved the batteries into the kernel
without touching `crates/quarry-*`. To migrate Quarry (one PR, in
`crates/quarry-*` only):

| Quarry copy | Replace with | Notes |
|---|---|---|
| `quarry_core::secrets::EnvPasswords` (`QUARRY_SECRET_<CONNECTION>`) | `windlass_core::secrets::EnvSecretStore<Quarry>` | Same naming rule (`secret_var_name`): the key's name uppercased, non-alphanumerics to `_`, empty counts as unset. Forwarded variables come for free (`scoped_to_caller`). |
| `quarry-cli/src/keychain.rs` (`KeychainSecretStore` copy, `service_in("quarry")`) | `windlass_keychain::KeychainSecretStore::platform(QUARRY.keychain_service)` and `windlass_keychain::secret_chain(keychain, env, "QUARRY_SECRET_")` | Same items (`quarry:<workspace id>` / `connections/<name>`). Tests: `KeychainSecretStore::with_store("quarry", mock::Store::new()?)`. |
| `PASSWORD_SCOPE` passed as `SecretKey.environment` | `SecretKey.scope` (same position in `SecretKey::new`) | Nothing to change but the field name, if read. |
| `quarry_core::audit::JsonlAudit` (rotation at 10 MB, three files) | `windlass_core::file_audit::FileAudit::builder(path).redact(Quarry::redact_input).redact_action("query.run", mask_sql_literals).open()` | Defaults are already 10 MB and three files. The kernel rotates when the next line would pass the limit (Quarry: once the file reached it), writes on a background thread (call `flush()` before reading the file in tests) and logs write errors with `tracing` instead of `eprintln!`. The path can come from `QUARRY.audit_path()` (`<state dir>/quarry/audit.jsonl`) unless `QUARRY_AUDIT_LOG` is set. |
| `SharedAudit` newtype in `quarry-core/src/lib.rs` | `RegistryBuilder::shared_audit(Arc<dyn AuditSink>)` | Delete the newtype. |
| `quarry-cli/src/agent_caller.rs` (`QUARRY_CALLER`, `DETECTION_VARS`, `detect`, `normalize`) | `windlass_cli::AgentDetector::for_identity(&QUARRY)` (`detect_process`, `detection_vars`) | Same harness list and normalization; `Detection.variable` is a `String`. |
| `quarry-cli/src/exit.rs` (`Code`, `Exit`, `code_of`, `code_for`) | `windlass_cli::{Code, Exit, code_of, code_for}` | `Code::NO_APPROVER` is `Code::APPROVAL_NEEDED` (3). The kernel's `code_for` maps only `invalid_input`/`not_found` to 2; keep Quarry's `ApprovalRequired => Code::APPROVAL_NEEDED` arm before calling it. |
| `Ctx::user_only` in `quarry-cli/src/commands/mod.rs` | `windlass_cli::user_only(detection, "quarry", command)` | The kernel's message says "run `<command>`" and "a secret value" (Quarry's said "run it" and "a password"); update Quarry's test expectation if it pins the text. |

## Deferred in the spike (not kernel friction)

- Daemon, MCP (`quarry mcp`), interactive approvals (`quarry approvals`):
  wave 2. Until then an agent's `ask` exits 3.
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
- **F4/F5 again:** `query.save` and `connection.add` build their approval
  prompts in `QuarryPolicy` by reading raw JSON input, because the policy
  is the only place a prompt is made. A per-action `resolve_target` hook
  would keep each prompt with its action and typed input.
- **F13 again:** rotation is now a second copy of `FileAudit`'s logic
  (`quarry_core::audit::JsonlAudit`). A kernel `FileAudit` parameterized by
  the product's state directory would remove both copies. SQL is still
  audited verbatim.
