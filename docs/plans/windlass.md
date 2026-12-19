# Windlass: a shared kernel for agent-ready local apps

Status: **plan, December 2026.** The decision is recorded in ARCHITECTURE.md
§15. This file is the working plan: waves, workstreams, acceptance checks.
Update it as workstreams land.

## Why

Dispatcher's most reusable part isn't its HTTP code. It's the machinery that
makes a local-first app usable by people, the CLI and coding agents through
the same path:

- an action registry: typed, schema'd, side-effect-tagged
- approvals with per-caller policy, an audit log and redaction
- jobs and an event bus
- a `SecretStore` backed by the OS keychain, and comment-preserving TOML writes
- a background daemon: lock, socket, upgrades, idle exit
- an MCP server and client generated from the registry

Little open source does this. Pulled out into a kernel, it lets us build more
native, open-source alternatives to slow or Electron/JVM tools, each one
agent-ready from day one. The first is a database client, **Quarry** (a
TablePlus / DataGrip / DBeaver alternative).

**Names.** The kernel is **Windlass**, crates `windlass-*`. (A windlass is the
winch that raises a ship's anchor: the machinery underneath. `windlass` and
`windlass-*` were free on crates.io in December 2026.) **Quarry** is the
database client's name, decided: crates `quarry-*`, binary `quarry`. The bare
`quarry` crate on crates.io is taken by an unrelated library, so nothing is
published under it. The GitHub repository will be `windlass-rs/quarry`; the
domain is to be decided (quarry.rs to check). Nothing new is named
`dispatcher-*`.

## Principles

1. **Extract from two products, not one.** Quarry is built *while* the
   kernel is extracted, so each kernel API is shaped by two users. Anything
   only Dispatcher needs stays in Dispatcher.
2. **Dispatcher doesn't change for its users.** These stay byte-for-byte the
   same: workspace files, socket and config paths, `DISPATCHER_*` env vars,
   keychain entries, action ids, CLI, MCP tool names and the wire protocol
   (both ends are the same build). The existing test suites are the guard: a
   workstream that has to change an assertion about user-visible behavior
   stops and asks.
3. **Non-breaking moves.** Code moves into `windlass-*` and the old path
   re-exports it (`pub use windlass_core::action;` in `dispatcher-core`), so
   downstream crates and in-flight branches keep compiling. Callers migrate
   to the new paths later, in a mechanical pass.
4. **The kernel knows no product.** No `windlass-*` crate mentions HTTP,
   requests, hosts, SQL, "dispatcher" or "quarry". Product-specific values
   (app name, config dir, env prefix, keychain service, socket name, MCP
   server name) come in through one `AppIdentity` value.
5. **Monorepo first, own repo later.** The kernel lives in this repo under
   `crates/windlass-*` until its API stops changing weekly. Then it moves to
   `windlass-rs/windlass` and is published to crates.io (wave 4).
6. **Open core holds** (ARCHITECTURE.md §10). The kernel and every local app
   are MIT OR Apache-2.0. Paid layers stay behind `Entitlements`, in separate
   repos.
7. **Apps are their domain.** Anything that isn't about the app's subject
   belongs in Windlass. For Dispatcher that subject is requests, HTTP and the
   browser; for Quarry it's connections, SQL, engines and its rules. When a
   second app would need the same code, the code goes into a kernel crate
   (or an opt-in extension), not into both apps. The measure is how much of
   each app is not domain code, and every wave should shrink it.

## Kernel boundary

What goes where. "Seam" marks coupling to cut before or during the move.

| Today (`dispatcher-core` unless noted) | Goes to | Notes |
|---|---|---|
| `action/` (registry, context, jobs, audit, approval broker, redact, error, id) | `windlass-core` | Seams S1–S3 |
| `events.rs` | `windlass-core` (generic part) | Seam S4 |
| `secrets.rs` | `windlass-core` | already generic; the env store too (W2-F) |
| `dispatcher-host` keychain store, `FileAudit` | `windlass-keychain`, `windlass-core::file_audit` | done (W2-F); Dispatcher's names and settings stay in the host |
| `dispatcher-cli` agent detection, exit codes | `windlass-cli` | done (W2-F) |
| `dispatcher-cli` daemon wiring, `daemon`/`approvals` logic, harness table, `mcp config --apply` | `windlass-cli` | done (W2-G); clap types and `daemon run` stay in `dispatcher-cli` |
| `dispatcher-core` `approval.*` actions, known workspaces | `windlass-core` (`approval_actions`, `known_roots`) | done (W2-G); Dispatcher keeps its schema texts and file |
| `dispatcher-daemon` MCP HTTP token helpers | `windlass-mcp::http_token` | done (W2-G) |
| `entitlements.rs` | `windlass-core` | already generic |
| `toml_merge.rs` | `windlass-core` | one `model` reference to cut |
| `store.rs` (`WorkspaceStore`, `FsStore`) | `windlass-core` if generic after review | |
| `mask.rs` | split: generic masking → kernel, HTTP headers stay | |
| `policy/` | split (W2-B): rule engine → `windlass_core::policy`, `PolicyRule` and host targets stay | Seam S5 |
| `model`, `workspace`, `id`, `interpolate`, `expect`, `convert`, `transport`, `network`, `session`, `state`, `actions/` | stay in `dispatcher-core` | `interpolate` may become `windlass-vars` once Quarry needs it |
| `dispatcher-protocol` | `windlass-protocol` | done (W2-A); `dispatcher-protocol` keeps `DISPATCHER` and re-exports |
| `dispatcher-daemon` (lifecycle parts) | `windlass-daemon` | done (W2-A); the file watcher, browser bridge and MCP HTTP wiring stay |
| `dispatcher-mcp` | `windlass-mcp` | done (W2-A); `dispatcher-mcp` keeps the preset and Dispatcher's MCP tests |
| `dispatcher-host` | stays per product | kernel may offer a small `HostBuilder` base |
| `dispatcher-agent` | stays (parked, §14) | |
| GPUI shell (window, palette, approvals panel, settings, theme tokens) | `windlass-ui` (wave 2) | the gpui-component rule moves with it |

### Seams found so far

- **S1: approval target.** `action/approval.rs` and `action/context.rs` hold
  `policy::RequestTarget` (an HTTP request). The kernel needs a generic
  `ApprovalTarget`: what the action will touch, readable by a person,
  resolved without secrets (for example kind, a resource like a host or a
  database, a summary, details as JSON). It's produced by a product-provided
  resolver service. Dispatcher maps `RequestTarget` into it. Approval
  prompts and audit lines for Dispatcher must read exactly as they do today.
- **S2: registry → `PolicyService`.** `action/registry.rs` looks up the
  concrete `policy::PolicyService` and calls `policy::caller_label` /
  `policy::sanitize`. Go through the existing `ApprovalPolicy` trait (or a
  new one), and move the label/sanitize helpers into the kernel.
- **S3: redact tests use `convert`.** Those tests move to `dispatcher-core`;
  the redaction framework stays generic.
- **S4: events.** `Event` mixes generic variants (`Action*`, `ActionsChanged`,
  `Job*`, `Approval*`) with product ones (`WorkspaceOpened`, `RequestChanged`,
  `ResponseReceived`, `BrowserChanged`, `Agent*`). The kernel owns the
  generic variants plus an extension point for product events. The JSON a
  Dispatcher client sees must stay the same.
- **S5: policy engine.** The rule file and matching (caller, action glob,
  decision, first match wins) are generic; the `host` conditions and
  `RequestTarget` resolution are Dispatcher's. Split into a kernel engine
  with pluggable conditions (wave 2, once Quarry's targets exist to test the
  shape).
- **Identity.** Hard-coded `dispatcher` names in protocol, daemon, MCP,
  secrets and paths become fields of `AppIdentity` (name, display name,
  config dir name, env prefix, keychain service prefix, socket file name,
  MCP server name). Dispatcher's identity reproduces today's values exactly.

## Quarry v0.1: the database client

**Goal:** the database tool your coding agent can use safely. The pitch is
the same as Dispatcher's, for databases.

- **Engines:** SQLite and Postgres first, through `sqlx`. Then more behind
  one `Engine` trait (see "Engines" below).
- **Workspace:** a directory in git, for example `quarry.toml`,
  `connections/<name>.toml` (host, port, db, user, `tags = ["prod"]`) and
  `queries/**/*.sql` (saved queries; metadata in a leading comment block or
  a sidecar TOML, decided in the spike). Passwords are only in the keychain
  through `secret.set`.
- **Actions** (small core MCP group, per the "few MCP tools" preference):
  `connection.list`, `connection.test`, `schema.describe` (schemas, tables,
  columns, indexes, FKs), `query.run`, `query.explain`; then `query.save`,
  `query.list`, `connection.add`.
- **Safety model:**
  - Classify each statement with `sqlparser`: read, write, DDL, unknown.
  - Reads run in a read-only transaction (Postgres `SET TRANSACTION READ
    ONLY`, SQLite `PRAGMA query_only`) as defense in depth.
  - Row limit and statement timeout are on by default.
  - Agents are allowed reads by default; writes, DDL and unknown ask. Any
    connection tagged `prod` always asks.
  - The approval target is "connection + statement kind + summary" (this is
    what S1/S5 must express).
- **Surfaces:** `quarry` CLI (one module per subcommand, like `dispatch`),
  MCP over stdio and through the daemon, then a GPUI app on `windlass-ui`.
- **Tests:** SQLite in-memory and temp files always run. Postgres tests are
  gated on `QUARRY_TEST_POSTGRES_URL` (CI service container in wave 3). No
  real keychain; same rules as Dispatcher's CLAUDE.md.
- **Release plumbing:** Quarry crates are `publish = false` and excluded from
  release-plz (`release = false`) until Quarry has its own release flow, so
  they never bump Dispatcher's version.

### Engines

Every engine implements one `Engine` trait: connect, test, describe,
classify (the `sqlparser` dialect to use), run, explain, and **capabilities**.
Capabilities say what the engine can enforce: a read-only session, a
statement timeout, a server-side row limit, a cost estimate, branches. The
policy and the UI read capabilities instead of matching on engine names.
Results use one columnar type, with Arrow as the interchange format, so big
warehouse results and the grid share one path.

Engines come in three families, by how we reach them:

| Family | Engines | How |
|---|---|---|
| Native Rust drivers | Postgres and anything that speaks its protocol (Neon, Supabase, CockroachDB, AlloyDB, Timescale), MySQL/MariaDB/PlanetScale, SQLite/libSQL/Turso, DuckDB/MotherDuck, ClickHouse | `sqlx`, `tokio-postgres`, `duckdb`, `clickhouse` |
| Warehouse REST APIs | Snowflake (SQL API), Databricks (Statement Execution API), BigQuery (jobs API) | `reqwest` + the engine's auth (key pair / OAuth / PAT / service account); credentials only in the keychain |
| ADBC fallback | anything with an Arrow ADBC driver (Snowflake, Flight SQL, ...) | ADBC driver manager; driver loaded at runtime, optional feature |

Warehouses change the safety model in two ways:
- **Read-only is a role, not a transaction.** Connections name the role or
  warehouse to use. Agents default to a read-only role when one is
  configured, and the approval prompt shows which role runs the query.
- **Cost is a risk.** The approval target carries a cost estimate when the
  engine has one (BigQuery dry-run bytes, Snowflake/Databricks EXPLAIN).
  Policy can ask above a threshold, for example "agents may read, but ask
  when a query scans more than 10 GB".

**Engine-native features**, as actions, only where the engine has them:
- **Neon:** `branch.create` / `branch.delete` / `branch.reset` through the
  Neon API. An agent tests a migration on a throwaway branch, then the user
  applies it to main. Branch from a point in time for "what did this table
  look like yesterday". This is a strong safe-agent story.
- **Snowflake/Databricks:** warehouse/cluster selection and the query
  history of the current session.
- **BigQuery:** dry runs as `query.estimate`.

Order: Postgres + SQLite (v0.1), then Neon branches, MySQL, DuckDB (v0.2),
then Snowflake, Databricks, BigQuery, ClickHouse (v0.3). Warehouse tests
run against recorded HTTP fixtures (wiremock), plus live jobs gated on
credentials in CI secrets.

## Waves

Workstreams in a wave run in parallel, each in its own worktree and branch
with its own PR. The plan's owner reviews and merges. Each wave starts from
main with the previous wave merged.

### Wave 1: seams and a second user (now)

| ID | Workstream | Touches | Done when |
|---|---|---|---|
| W1-A | **windlass-core**: create the crate, move `action/`, `secrets`, `entitlements`, the generic part of `events` and `toml_merge`; cut S1–S4; `dispatcher-core` re-exports the moved modules | core, new crate; callers only if a re-export can't cover them | every test passes unchanged; `windlass-core` depends on no workspace crate and contains no product words |
| W1-B | **AppIdentity in protocol + daemon**: one identity value replaces hard-coded names/paths in `dispatcher-protocol` and `dispatcher-daemon`; Dispatcher passes its own | protocol, daemon, small call-site changes in cli/app/host | same socket, lock, env vars, build-id behavior; tests unchanged |
| W1-C | **Configurable MCP**: server name/version/instructions, tool groups, hidden-action rules and the client config path become config the product passes in | mcp, call sites in cli/daemon | `dispatch mcp` output identical (tool list snapshot test added first) |
| W1-D | **Quarry spike**: `crates/quarry-core` (actions over sqlx, SQLite + Postgres) and `crates/quarry-cli` (`quarry`, embedded host only), built only on public `dispatcher-core` APIs; writes `docs/plans/quarry-friction.md` listing each place the kernel felt HTTP-shaped | new crates, root Cargo.toml, release-plz.toml | `quarry query run` and `quarry schema describe` work against SQLite with approvals and audit; friction doc lists concrete seams |

W1-A, W1-B and W1-C overlap only at call sites. W1-D uses `dispatcher_core::`
paths that W1-A keeps working through re-exports. Merge order: A, then B and
C, then D, merging main into each branch in between.

### Wave 2: kernel crates and Quarry on the kernel

- **W2-A (done):** move protocol/daemon/mcp into `windlass-protocol`,
  `windlass-daemon` and `windlass-mcp` (mechanical; old crates re-export or
  become thin), then migrate Dispatcher's imports off the re-exports.
  As built (ARCHITECTURE.md §15): the protocol is generic over the
  product's event type (`Backend::Event`), the daemon over a `DaemonApp`,
  the MCP server over the event type and the MCP client over the
  registry's product; `McpIdentity`/`ClientConfigLocation` folded into
  `AppIdentity`, which also carries the release flag. Imports of generic
  items in the CLI, host and daemon now name `windlass-*`; `dispatcher-app`
  and the tests still use the re-exports (the app waits for W2-C). Left
  for later: the MCP HTTP token-file helpers (still in `dispatcher-daemon`),
  a generic file watcher, and dropping the re-export shims once no caller
  uses them.
- **W2-B (done, branch `windlass/policy`):** S5, the policy engine split.
  As built (ARCHITECTURE.md §15): `windlass_core::policy` holds the rule
  engine (`PolicyEngine<R: Rule>`: rule files, fixed/user/built-in tiers,
  workspace files that only tighten, first match wins, `explain`,
  comment-preserving add/remove); a product's rule type implements `Rule`
  and supplies `Condition`s over its resolved target. Dispatcher's
  `PolicyRule` (host, env, method) is the first implementation; its file
  format, decisions, prompts and `policy.*` outputs are pinned by
  `dispatcher-core/tests/policy_snapshot.rs`. Also in W2-B: per-action
  async `TargetResolver`s before `ApprovalPolicy::decide` (F4), per-call
  side effects (`ApprovalTarget::with_effect`, F7), `InvocationId` (F3) and
  one way to ask (`Ask`, `ApprovalBroker::ask_for`, F10). Quarry's
  connection/kind/tag conditions are the follow-up (quarry-friction.md,
  "Quarry on the policy engine").
- **W2-C:** `windlass-ui`: the GPUI app shell (window, palette, approvals
  panel, settings, theme tokens from the brand). `gpui-component` stays
  confined to the `ui/` module of `windlass-ui` and `dispatcher-app`.
  **Done (branch `windlass/ui`):** the `ui/` wrapper, the palette
  (`Palette<C>`), the approval cards (`ApprovalStack` with an
  `ApprovalPresenter` hook) and the status-bar pieces moved, behind an
  `ActionClient` trait instead of protocol's `Backend`. Deferred until
  Quarry's window shapes them: a Settings frame (Dispatcher's sections run
  `dispatch`) and brand theme tokens (the app uses gpui-component's dark
  theme today, so applying them is a visual change of its own).
- **W2-D:** Quarry on the kernel: daemon, MCP (`quarry mcp`, core group),
  approvals with real targets, `quarry setup` for harness config.
  **Done (branch `quarry/daemon-mcp`)** except `quarry setup`: the
  `quarry-daemon` crate (`QUARRY` identity, daemon app, MCP preset),
  `quarry daemon|approvals|mcp`, and `mcp config` as snippets only. Calls
  name their workspace (one daemon serves all). Friction F19–F26 in
  `quarry-friction.md`: mostly `dispatcher-cli` code a `windlass-cli` crate
  should own.
- **W2-F (done, branch `windlass/batteries`):** the batteries every app
  needs (quarry-friction F12–F14, F16): the env secret store generic over
  the product and `SecretKey.scope` in `windlass-core`; the OS keychain
  store in a new `windlass-keychain`; the JSONL `FileAudit` with rotation,
  a filter and per-action redaction in `windlass-core`, its path from
  `AppIdentity::audit_path`; agent detection, exit codes and user-only
  refusals in a new `windlass-cli`; `RegistryBuilder::shared_policy` /
  `shared_audit`. Dispatcher's keychain items, variables, audit lines and
  path, exit codes and messages are unchanged (pinned by tests). Quarry is
  not migrated yet; `quarry-friction.md`, "Migration", lists what each of
  its copies becomes.
- **W2-G (done, branch `windlass/kernel-round-2`):** the rest of what
  Quarry copied (quarry-friction F19–F26): the `approval.*` actions and
  the "agents never answer approvals" rule in `windlass-core`; the CLI's
  daemon wiring, `daemon start|stop|restart|status`, the approvals console,
  the agent backend (waiting notice, exit 3), harness detection and the
  MCP client-config writer in `windlass-cli` (a `CliApp` carries the
  product's names and texts); an optional client root in the handshake;
  wildcard hidden MCP arguments; a settable no-responder timeout; the MCP
  HTTP token helpers in `windlass-mcp`; and `KnownRoots`. Dispatcher's
  output is unchanged. Quarry is not migrated yet;
  `quarry-friction.md`, "Round 2", lists what each of its copies becomes.
- **W2-E:** a `windlass` example app (`examples/notes`-sized) that proves a
  new product takes about a day: identity, two actions, CLI, MCP.

### Wave 3: Quarry desktop and v0.1

- **Domain-only apps** (principle 7). Audit each app (Dispatcher, Quarry,
  the example app) for code that isn't about its domain, then move it into
  the kernel. Candidates, to confirm against the example app's friction
  list:
  - A generic **workspace**: a directory of TOML files in git, `find_root`,
    revisions and concurrent-edit checks, `toml_edit` writes that keep
    comments, the file watcher, known roots. Apps describe only their file
    kinds.
  - **Standard CLI commands** as an opt-in clap feature of `windlass-cli`:
    `daemon`, `approvals`, `mcp`, `mcp config`, `actions list`, `call`,
    `policy rules|test`, `completions`, `setup`. An app adds only its
    domain subcommands.
    **Done** (`windlass/runtime-ergonomics`): `windlass_cli::commands`
    behind the `clap` feature, with an app's `AppRuntime`; Notes and
    Quarry use it, `policy rules|test` included (the kernel's `policy.*`
    actions).
  - **Standard actions:** `policy.rules` and `policy.test` (generic over the
    product's rule type) next to the `approval.*` actions. **Done**
    (policy ergonomics, below).
  - **Policy ergonomics (done):** example-friction E1–E6. A rule type is
    `policy_rule!` plus its conditions; each condition matches, describes
    and (when it knows more than the note) explains itself; `EnginePolicy`
    with `PolicyHooks` replaces each app's `ApprovalPolicy`;
    `PolicyEngine::visible` filters listings; `ResolveContext::service`
    returns a `Result`. Non-test policy code: notes 346 → 171 lines,
    Quarry 971 → 541 (ARCHITECTURE.md §15).
  - **Daemon serving:** MCP over HTTP and the token/origin guard wired in by
    `windlass-daemon`, so a product turns it on with one flag.
    **Done** (`windlass/runtime-ergonomics`): `windlass_daemon::RegistryApp`
    (`mcp-http` feature) and `windlass_cli::daemon::run_foreground`;
    `daemon run --mcp-http [ADDR]` for every app on the standard commands.
    Also done there: client roots in-process and over HTTP (`?root=`),
    `run_main`, `AppIdentity` config/state paths, `MapInvocation`,
    `cli_product_texts!` (example-friction E7–E16, quarry-friction
    F29–F32).
  - **App shell:** the settings frame (daemon, MCP clients, approvals,
    harness setup) and the brand theme in `windlass-ui`.
  - **Interpolation and environments** (`{{var}}` layers), if a second app
    needs them.
  - Track lines of non-domain code per app in each wave's report.
    `windlass/runtime-ergonomics`: Notes' `main`/`backend`/`daemon`/`mcp`
    572 → 231 lines (about 110 of them its note commands), Quarry's CLI
    and daemon glue (its `policy` command included) 1,374 → 395 (non-blank, non-comment, tests excluded).

- Quarry GPUI app: connection tree, editor with results grid, schema
  browser, approvals.
- Postgres CI job (service container), MySQL engine.
- Quarry's repo (`windlass-rs/quarry`), release flow (DMG + brew), and a
  site at `quarry.windlass.rs`. It depends on windlass by git until wave 4.

- **App sites under windlass.rs.** New apps don't get their own domain.
  - Each app's site lives in its app's repo and deploys as its own Worker to
    `<app>.windlass.rs` (a Cloudflare custom domain on the windlass.rs zone:
    free, one line in `wrangler.jsonc`).
  - Its install script is `<app>.windlass.rs/install`.
  - windlass.rs is the hub: kernel docs and an apps page linking every app.
  - Packages share the org's tap (`brew install windlass-rs/tap/<app>`).
  - An app gets its own domain only once it earns one. The subdomain then
    redirects to it.
  - Dispatcher keeps dispatche.rs, which is already live and referenced by
    the installer, formulas and extension; `dispatcher.windlass.rs`
    redirects there.

- **App mesh** (Windlass apps on the same computer). Each app keeps its own
  daemon, version and keychain items; there is no shared process. Windlass
  defines the convention:
  - **Discovery:** each running daemon writes
    `~/.windlass/apps/<name>.json` (name, version, socket, protocol
    version) and removes it on exit.
  - **One approvals inbox:** `approvals watch` and the app's approvals panel
    show and answer requests from every Windlass app.
  - **Optional single MCP entry:** a `windlass mcp` proxy exposes every
    installed app's tools under one server config. Each app's own server
    stays, and tool groups still apply.
  - **Cross-app policy:** rules about a caller ("Claude Code may read
    anywhere") that every app honors; an app's own rules take priority.
  - **Cross-app calls:** one app invokes another's actions through that
    app's daemon, so its approvals and audit still apply.
  - Wave 1/2 constraint: the protocol handshake must carry the app identity
    and protocol version, so a client can tell which app it reached.

- **Generated artifacts, as opt-in extensions.** A Windlass app needs nothing
  but its registry. Everything generated from the registry's specs is an
  extension the app opts into: a separate crate or a cargo feature, never a
  kernel requirement.
  - **Schema export:** `<app> actions export` in `windlass-cli` writes every
    action's id, side effect and input/output JSON Schemas to one JSON file.
    Anyone can then generate clients with existing tools.
  - **Docs:** a `windlass-docs` crate generalizes Dispatcher's
    `docs export` → `site/generated/` → Starlight reference pages. Any app
    gets action reference pages, and its CLI tree and file schemas when it
    provides them, plus a CI drift check like Dispatcher's. windlass.rs
    documents the kernel's own actions (`approval.*`) this way.
  - **Typed Rust client (maybe):** `client.call::<A>(input)` in
    `windlass-protocol`, returning `A::Output`. Built when the app mesh's
    cross-app calls need it.
  - **Later, only for a real consumer** (a VS Code extension, a web UI, CI):
    TypeScript/Python SDKs or an OpenAPI document, each its own optional
    extension built on the schema export.

### Wave 4: Windlass on its own

- Move `crates/windlass-*` to `windlass-rs/windlass`, publish to crates.io,
  docs site, `cargo generate` template, semver checks.
- Dispatcher and Quarry depend on the published crates.
- Choose product 3. Candidates: an HTTP debugging proxy (Charles/Proxyman),
  a local trace/log viewer (OpenTelemetry), a notes app (Obsidian), a
  launcher (Raycast).

## Rules for every workstream

- Read CLAUDE.md, ARCHITECTURE.md (§1, §2, §4, §8b at least) and this plan.
- Before each commit: `cargo fmt --all`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`.
- Small focused commits with imperative subjects. The PR title is a
  Conventional Commit: `refactor:` for moves, `feat:` for Quarry (scope
  `quarry`, which stays out of Dispatcher's changelog via release-plz).
- Update ARCHITECTURE.md §2 and CLAUDE.md "Crate boundaries" in the same PR
  when a crate is added or a boundary moves.
- Never edit user-visible Dispatcher behavior or test expectations to make a
  move compile. Stop and report instead.
- Pushed branches are updated with `git merge origin/main`, never rebase +
  force-push.
