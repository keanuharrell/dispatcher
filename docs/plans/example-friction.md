# The example app: where the kernel made a new product harder

Status: **findings from workstream W2-E, December 2026.** The notes app
(`examples/notes`, see its README) is the third user of the kernel, after
Dispatcher and Quarry, and the first written from scratch on the round-2
kernel (`windlass-cli`'s `CliApp`, `approval_actions`, `KnownRoots`). It
uses only `windlass-*` crates. Each item says where it hurt, what the app
did, and what the kernel could offer. Numbering continues Quarry's
(`quarry-friction.md` ends at F29).

## Size and time

**After `windlass/runtime-ergonomics`** (wave 3, E7–E16): `main.rs`,
`backend.rs`, `daemon.rs` and `mcp.rs` went from 572 to 231 non-blank,
non-comment lines (`backend.rs` and `daemon.rs` are gone); of the 231,
about 110 are the note commands themselves (their clap variants, inputs
and printing), the rest the `AppRuntime` and `main`. Notes gained
`actions`, `call`, `policy`, `setup`, `completions` and `daemon run
--mcp-http`.
The numbers below are from W2-E.

- **1,677 lines of code** (2,086 with comments and blank lines), tests
  excluded: `main.rs` 433, `actions.rs` 350, `workspace.rs` 232,
  `policy/mod.rs` 203, `policy/rule.rs` 143, `lib.rs` 97, `backend.rs`
  60, `daemon.rs` 40, `mcp.rs` 39, rule files 42, `Cargo.toml` 38. Tests:
  about 840 lines.
- About 580 lines are the app (files on disk, action bodies), 390 the
  policy, 700 glue for the surfaces. The glue is where the items below
  live: with them fixed, an estimated 350–400 lines go away.
- **Time:** about an hour of agent time end to end, half of it reading the
  kernel and Quarry; the code compiled and the tests passed nearly first
  time because Quarry showed every pattern. One bug (E8) cost a manual
  session. A person new to the kernel should budget the day the plan
  promises, mostly for E1, E2 and E5.

## Policy

### E1. No adapter from the rule engine to an `ApprovalPolicy` (done)

`PolicyEngine<R>` evaluates, but every product still writes the
`ApprovalPolicy` around it: `decide` (build the `Subject`, evaluate), the
`Evaluation` → `Decision` mapping, the prompt, the `GrantScope` from
`allow_session`, the `ApprovalContext`, `shared_services` for the engine
and `resolvers` for each action id. Notes: about 80 lines
(`policy/mod.rs`), Quarry's is about 130. They differ only in the
prompt text and the grant key. **Kernel:** an `EnginePolicy<R>` that does
all of it, with a product hook for the prompt and the grant scope
(defaults: "<caller> wants to run <action>", `Action`/`Never` from
`allow_session`).
**Done:** `windlass_core::policy::EnginePolicy<R>` with `PolicyHooks<R>`
(`prompt`, `reason`, `grant_key`, `hand_off`, `caller_label`, all with
defaults) and `.resolve(actions, resolver)`. Notes overrides only the
prompt; Quarry the prompt, three ask reasons of its own built-in rules,
the grant key and the hand-off of the database target.

### E2. A rule type repeats the kernel's seven fields (done)

`NoteRule` re-declares `id`, `note`, `caller`, `action`, `effect`,
`decision`, `allow_session` with the same serde defaults
(`star`/`is_star`/`yes`/`is_true` helpers), then `new`, `head`, `set_id`,
`set_note`: about 60 lines identical to `QuarryRule`. `#[serde(flatten)]`
of a shared struct doesn't work because the rule needs
`deny_unknown_fields`. **Kernel:** a `rule!` macro or derive that
generates the common fields and the `Rule` boilerplate, leaving only the
product's conditions.
**Done:** `windlass_core::policy_rule!`, a declarative macro (no new
crate): it writes one plain struct, so `deny_unknown_fields` and the TOML
error positions stay exact, and implements `RuleFields` (split out of
`Rule`). Dispatcher keeps its hand-written rule: its kernel fields carry
its own published schema docs.

### E3. Conditions are written three times (done)

Each condition key appears in the struct (serde), in
`describe_conditions` and in `write_conditions` (by hand into
`toml_edit`), though the type already derives `Serialize`. **Kernel:** a
default `write_conditions` that serializes the rule and copies the
non-kernel keys.
**Done:** `Condition::describe`, and defaults for `describe_conditions`
(the conditions' words) and `write_conditions` (the serialized non-kernel
keys, in field order). All three apps, Dispatcher included, dropped both.

### E4. No per-item visibility (done)

The policy decides per call. `note.list` and `note.search` return many
notes, and a private one must not be among them for an agent. The handler
re-evaluates the engine for each note with a made-up `note.get` subject
(`policy::visible`) and drops the denied ones. It works and keeps the rule
as data, but every app with private items will rediscover it. **Kernel:**
`PolicyEngine::allows(caller, action, effect, target) -> bool`, and a
documented pattern ("filter results with the read action's decision").
**Done:** `PolicyEngine::allows` and `PolicyEngine::visible(caller,
action, effect, items, target)`.

### E5. A condition can't explain its own match (done)

The `known-roots` rule's `note` is generic ("not one the user approved");
the useful text (which root, and "run `notes init <root>`") comes from
`KnownRoots::check_caller` in the resolver. The app carries it in a
`#[serde(skip)]` field of the target and special-cases
`fixed:known-roots` when building the denial. Quarry does the same for
two rules. **Kernel:** let `Condition::check` return a "why it matched"
the `Evaluation` keeps, or let a target supply a reason for a rule id.
**Done:** `Condition::explain(subject, rule) -> Option<String>`, asked of
the deciding rule's conditions; the first answer is the evaluation's
reason, ahead of the note. Notes' and Quarry's `workspace = "unapproved"`
conditions explain with the target's text (no `serde(skip)`, no rule ids).
Quarry's three ask reasons that quote the call (`builtin:prod`,
`builtin:unknown`, `builtin:ask`) are words of its own built-in rules, in
its `PolicyHooks::reason`.

### E6. `ResolveContext::service` and `ActionContext::service` disagree (done)

One returns `Option<Arc<T>>`, the other `Result<Arc<T>, ActionError>`; a
resolver writes its own "service not installed" error. **Kernel:** the
same `Result` on both.
**Done:** both return `Result<Arc<T>, ActionError>` (an `internal` error
naming the type).

## Surfaces

### E7. The CLI can't send a client root, so every action takes `workspace`

**Done** (`windlass/runtime-ergonomics`): `windlass_cli::backend::open_backend_at` (and `commands::open`) sends the workspace as the client root, `RegistryBackend::with_client_root` does the same in-process, and `?root=` on the MCP HTTP URL over HTTP. Notes' actions and resolver read `client_root()` after the input's own `workspace`; `backend.rs` is gone.

Round 2 added `ClientInfo::root` and `ActionContext::client_root`, but
`open_backend` always handshakes with `CliApp::client_info()`, which has
no root, and an in-process `RegistryBackend` or `McpServer::in_process`
has no way to set one either. So the app does what Quarry does: a
`workspace` field in every `note.*` input, a `Backend` wrapper that fills
it in (`backend.rs`, 60 lines, a copy of Quarry's `CallDefaults` minus
the secrets), and an MCP hidden argument. **Kernel:** `CliApp::with_root`
(or a root argument to `open_backend` and `connect_or_start_as`) and a
default root for `RegistryBackend`; then actions read
`cx.client_root()` and the field, the wrapper and the hidden argument go.

### E8. `RegistryBackend::tokio` panics outside a runtime

**Done** (`windlass/runtime-ergonomics`): `RegistryBackend::try_tokio` returns `NoRuntime`; `tokio` no longer panics (each job spawns on the runtime current then). `run_foreground` logs a failed start, and `connect_or_start` shows the log's last `error:` line.

Building the daemon's backend before `runtime.block_on` panicked with
"there is no reactor running"; the daemon died at start and the CLI only
said "exited before it was ready; see <log>". Quarry never hit it because
its `run` is async. **Kernel:** take a runtime `Handle`, return an error,
or at least say so in the doc comment.

### E9. Every app writes the same `daemon run`

**Done** (`windlass/runtime-ergonomics`): `windlass_daemon::RegistryApp` (with `mcp-http`: `with_mcp_http`) and `windlass_cli::daemon::run_foreground`; with the `clap` feature, `daemon run [--mcp-http [ADDR]]` is the kernel's. `daemon.rs` is gone.

A `DaemonApp` impl that only hands over the registry and a backend, the
runtime, logging to stderr or the log file, the `replaceable` rule
(`detached && no idle timeout`), and the idle-timeout flag: about 60
lines (`daemon.rs` plus the `Run` arm in `main.rs`), the same as
Quarry's. **Kernel:** `windlass_daemon::RegistryApp` (a ready
`DaemonApp` over a registry) and `windlass_cli::daemon::run_foreground(app,
socket, idle, detached, verbose, build)`.

### E10. The MCP stdio proxy is copied

**Done** (`windlass/runtime-ergonomics`): `windlass_cli::mcp::{connect, serve_stdio}` (feature `mcp`); `PerClientBackend` checks `windlass_protocol::is_connection_error` (`details.daemon` on every protocol error) instead of the `daemon:` prefix.

The `Connect` closure (client kind `mcp`, `with_reconnects(true)`,
`connect_or_start_as`, errors mapped to a `transport` error whose message
starts with `daemon:`, which `PerClientBackend` matches on) is the same
in Dispatcher, Quarry and Notes. **Kernel:**
`windlass_cli::mcp::serve_stdio(app, socket, product, groups, wrap)`,
and an error type instead of the `daemon:` prefix.

### E11. No clap types

**Done** (`windlass/runtime-ergonomics`): feature `clap`: `windlass_cli::commands` (`GlobalArgs`, `StandardCommand`, `AppRuntime`, `parse`, `run`, `open`); `McpClient` is a `ValueEnum`. `policy rules|test` runs the kernel's `policy.*` actions.

`daemon run|start|stop|restart|status`, `approvals
list|watch|allow|deny|grants|revoke` and `mcp config --client` are
declared by each app and mapped onto `windlass_cli`'s enums by hand;
`McpClient` isn't a `ValueEnum`, so the app parses client names itself.
About 120 lines of `main.rs`. **Kernel:** an optional `clap` feature in
`windlass-cli` with `Args`/`Subcommand` types and a `run` for each.

### E12. `main` is the same 20 lines everywhere

**Done** (`windlass/runtime-ergonomics`): `windlass_cli::run_main(app, run)`, `Exit::from(ActionError)`, `code_for_error`, and the process audit log in `windlass_cli::audit` (flushed by `run_main`; `FileAudit` also flushes on drop).

Map an `ActionError` to an `Exit` (`code_for`), print `error: ...`, use
`code_of`, turn a failure into exit 3 when `approval_was_unanswerable()`,
and flush the audit log (F29) from a `static OnceLock<FileAudit>` the CLI
keeps so it can flush it. **Kernel:** `Exit::from(ActionError)` and
`windlass_cli::finish(result, audit) -> ExitCode`.

### E13. No config-file path on `AppIdentity`

**Done** (`windlass/runtime-ergonomics`): `AppIdentity::config_file`, `state_file`, `policy_path` (`<PREFIX>_POLICY_FILE`) and `audit_log_path` (`<PREFIX>_AUDIT_LOG`). Notes and Quarry dropped `dirs`.

The identity knows the state dir, the audit log and the known-roots file,
but not the config dir, so the user's `policy.toml` needs the `dirs`
crate and a hand-made `$NOTES_POLICY_FILE` override, and the audit log's
override (`$NOTES_AUDIT_LOG`) is app-defined too (Quarry: `QUARRY_*`,
spelled the same way by convention only). **Kernel:**
`AppIdentity::config_file(name)` and `policy_path()`, with the `<PREFIX>_`
overrides built in.

### E14. Backend wrappers forward seven methods

**Done** (`windlass/runtime-ergonomics`): `windlass_protocol::MapInvocation` (any `Fn(Invocation) -> Invocation`, or an `InvocationMap`). The apps' wrappers are gone altogether (E7).

`WithWorkspace` changes one thing (the invocation) and forwards
`specs`, `spawn_job`, `jobs`, `job`, `cancel_job`, `subscribe`.
`ForwardSecretEnv`, `AgentCliBackend` and Quarry's `CallDefaults` do the
same. **Kernel:** a `MapInvocation<B, F>` backend.

### E15. The product's texts are written twice

**Done** (`windlass/runtime-ergonomics`): `windlass_core::cli_product_texts!(program: "notes", env_prefix: "NOTES")`, the same words Notes wrote by hand.

`Product` wants five sentences about where to answer approvals;
`CliApp::new` derives its own four from the program name. They say the
same thing. **Kernel:** default the `Product` texts from a name, as
`CliApp` does.

### E16. Concurrent `KnownRoots` writers lost entries or failed (fixed in this PR)

`KnownRoots::file` read the file, added the entry and wrote it back
through one fixed temporary name (`known-roots.json.tmp`). Two writers at
once (two `notes init`s, or the daemon and a CLI) renamed each other's
temporary file away (`cannot update the list of approved roots: No such
file or directory`) and the slower one's entry was lost: 30 parallel
`notes init`s kept 11. Linux CI showed it because `XDG_CONFIG_HOME` wins
over the test's `HOME`, so both e2e tests shared the runner's real file.
**Fixed in the kernel:** each writer uses its own temporary name, and
the read-modify-write holds an OS lock on `<file>.lock`
(`concurrent_adds_under_a_missing_directory_all_land`). The notes tests
now clear `XDG_*`. Quarry's tests set `QUARRY_WORKSPACES_FILE` and
Dispatcher's set `XDG_CONFIG_HOME`, so neither hit it in CI; both use the
same write path in real use (Dispatcher through `KnownRoots::cached_file`,
without the lock, since its process keeps its own view). **Since
`windlass/runtime-ergonomics`** `cached_file` writes take the same lock and
merge what other processes wrote
(`cached_writers_keep_each_others_entries`).

## Repository

- CI's `rust` path filter (`ci.yml`) lists `crates/**` but not
  `examples/**`: a change only under `examples/` skips the Rust jobs. Add
  `examples/**` there (left out of this PR, which stays in its files).

## What worked well

Worth keeping as they are: `AppIdentity` (one `const`), `Product` with
the kernel's own `Event` (no event type to write), `Action` (a struct per
action, schemas for free), rules as TOML with fixed/user/built-in tiers,
`TargetResolver` + `approved_target`, `KnownRoots::check_caller`,
`ApprovalBroker::no_responder` (agents exit 3 in-process with no extra
code), `open_backend`, the approvals console, `AgentDetector::detection_vars`
for tests, `<PREFIX>_TEST_NO_RESPONDER_MS`, and `HiddenActions`/
`hidden_arguments` with globs.
