# Dispatcher architecture

This document records the design decisions and the reasons behind them. When a
decision changes, update it here in the same change.

Research baseline: December 2026, with these versions:
- `gpui` 0.3.0
- `gpui-component` (git main at `c4e62e5`, pre-0.14)
- `reqwest` 0.13
- `wreq` 0.16
- `rmcp` 3.13
- `wasmtime` 51
- `bollard` 0.22
- `keyring` 4 / `keyring-core` 1
- `schemars` 1.2
- `jsonschema` 0.65

## 1. Principles

1. **Every capability is an action.** An action has an id, JSON schemas for its
   input and output, a side-effect level and a handler. Everything that calls
   it goes through the same registry:
   - the command palette
   - keybindings
   - the CLI
   - the built-in agent
   - the MCP server

   The UI never mutates workspace state directly: it calls actions and renders
   what they return or emit. This rule is how "anything a user can do, an agent
   can do" stays true.
2. **Headless core.** The core crates have no UI dependencies. The desktop app
   is one client of the core and the CLI is another.
3. **Local-first plain text.** A workspace is a directory of TOML files meant to
   live in git. Nothing is synced and there are no accounts. Secrets never go
   into workspace files.
4. **First-party modules use the plugin API shape.** A module contributes
   actions (and later transports, importers and panels) through a registration
   function. WASM plugins (M7) will register through the same interfaces.

## 2. Crates

The brief named the crates `dispatch-*`. On crates.io, `dispatch` and
`dispatch-core` are taken by unrelated projects, so the crates are named
`dispatcher-*` and stay publishable. The binary is still called `dispatch`.

```
crates/
  dispatcher-core/      model, workspace I/O, interpolation, action registry, events, secrets trait. No UI, no HTTP client.
  dispatcher-http/      transports (Direct now; Impersonated later behind a feature), installed into core's Transports service
  dispatcher-host/      composition root: builds a Host = core + all first-party modules + a tokio runtime
  dispatcher-protocol/  daemon wire protocol (JSON-RPC over a Unix socket): Backend trait, server loop, client. Depends only on core.
  dispatcher-daemon/    the daemon process: single-instance lock, socket lifecycle, file watcher, job GC, idle exit. Built on host.
  dispatcher-mcp/       M2: rmcp server (any Backend's actions as MCP tools; stdio helper, the daemon's HTTP router) and MCP client (external servers' tools as mcp.<server>.<tool> runtime actions; installed by host). Depends on core + protocol.
  dispatcher-ai/        M5: prompt files, runs (playground, comparison, tool-call recording), evals. Reuses dispatcher-agent's providers (§8c).
  dispatcher-cli/       `dispatch` binary (clap). Thin client over Host.
  dispatcher-app/       GPUI desktop app. Thin client over Host.
  # later
  dispatcher-agent/     M2: LLM providers, tool loop over the registry, approval policies
  dispatcher-browser/   M3/M4: native-messaging host, CDP, in-page transport
  dispatcher-containers M6: bollard
  dispatcher-plugin-api M7: WIT + wasmtime host
extension/              M3: Chrome MV3 extension
```

**Deviation from the brief: `dispatcher-host`.** The CLI and the app both need
the same assembled system: the registry, every first-party module, the secret
store, the tokio runtime and the event bus. Without a shared composition root,
each new module from M2 on (agent, MCP, browser) has to be wired up twice. The
host crate is small and has no UI dependencies. A headless MCP server
(`dispatch mcp serve`) will also reuse it.

Dependency direction (arrows point at dependencies):

```
cli ─┐
app ─┼─> host ─> http ─> core
     │        ├─> agent, mcp (client) ─> core
     │        └─> ai ─> agent
cli ───> daemon ─> host, protocol, mcp
cli ───> mcp ─> protocol, core
cli, app ─> protocol ─> core
```

- `core` depends on no other workspace crate.
- `http` depends only on `core`.
- `app` must not reach past `host` into module internals for behavior. It may
  use `core` model types for rendering.

## 2b. Process model: one daemon, many clients

Dispatcher runs as a long-lived per-user **daemon** (`dispatch daemon run`;
a separate `dispatcherd` binary may come later). It owns:
- the open workspaces
- the action registry
- the response store
- background jobs (monitors, long streams, agent runs, container log tails)
- the event bus

Every interface is a client of the daemon:

```
 GPUI window(s) ─┐
 dispatch CLI ───┤  JSON-RPC 2.0 over a local socket       ┌──────────────── daemon ────────────────┐
 MCP stdio shim ─┼────────────────────────────────────────▶│ Host: registry · jobs · workspaces ·   │
 other tools ────┘   (invoke · subscribe · jobs)           │ event bus · secrets · transports       │
 MCP clients ───── streamable HTTP on 127.0.0.1 ──────────▶│ (+ file watcher per open workspace)    │
                                                           └────────────────────────────────────────┘
```

- **Multi-instance.** One daemon per user serves any number of clients and any
  number of open workspaces, each keyed by its root path.
  - Several app windows, a CLI in a terminal and an agent over MCP can share
    the same workspace at the same time.
  - Every change is broadcast as an event, so all windows update live.
  - A file watcher turns manual edits and `git pull`s into the same events.
- **Concurrent writers.** Files carry a content-hash `Revision`.
  `request.update` accepts an expected revision and returns a `conflict` error
  instead of silently overwriting.
- **Background jobs.** Any action can run detached: `invoke` with `detach: true`
  returns a `job_id`. Actions marked `long_running` report progress and logs.
  `job.list`, `job.get`, `job.cancel` and `job.logs` are ordinary actions, so
  agents and the CLI manage jobs the same way the UI does.
- **Lifecycle.**
  - The daemon starts on demand: the app or CLI spawns it if its socket isn't
    answering, the way Docker and Gradle work.
  - A lock file makes sure only one daemon runs per user. Later, it can also
    be installed as a login item, LaunchAgent or systemd user service.
  - It keeps running while jobs or clients exist, and can exit after an idle
    timeout.
  - `dispatch daemon start|stop|status` manage it.
- **Embedded mode.** CI and one-shot scripts shouldn't need a daemon.
  - `Host` is an ordinary library type. `dispatch --no-daemon` runs everything
    in-process. That is also the default when `CI` is set or no daemon is
    running: without `--daemon`, the CLI uses a daemon only if one already
    answers, and never starts one (§8).
  - Clients program against one `Backend` trait with two implementations,
    `InProcess(Host)` and `Remote(Client)`. Behavior is identical either way,
    because both go through `Registry::invoke`.
- **Protocol** (`dispatcher-protocol` crate):
  - JSON-RPC 2.0 framed as newline-delimited JSON, over a Unix domain socket
    in a user-only directory (mode 0700). Windows will use a named pipe in a
    later milestone; until then the transport is `cfg(unix)`.
  - Methods: `initialize` (client name and kind, which yields the `Caller`),
    `actions.list`, `actions.invoke`, `jobs.*`, `events.subscribe`. Events
    arrive as notifications. See "Wire protocol" below.
  - It is versioned in `initialize`.
  - The MCP server is a thin adapter over the same Host:
    - stdio: `dispatch mcp` proxies to the daemon, auto-starting it.
    - HTTP: the daemon serves streamable HTTP on 127.0.0.1, with a bearer
      token stored in a 0600 file next to the socket (§8b).
- **Security.**
  - The socket is reachable only by the same OS user.
  - Each connection declares a client kind. The approval policy and audit log
    apply per `Caller`, so an MCP client is never treated as the UI.
  - The local HTTP endpoint requires the token and rejects non-loopback origins
    (DNS-rebinding protection).

Crates added by this model:
- `dispatcher-protocol`: wire types, plus a client with an auto-spawn helper.
- `dispatcher-daemon`: socket server, lifecycle and file watching, built on
  `dispatcher-host`.

The CLI and the app depend on `protocol` (remote) and `host` (embedded).
The CLI also depends on `daemon`, because the daemon process is
`dispatch daemon run`.

### Daemon lifecycle (as built, M1)

`dispatcher_daemon::run(DaemonConfig, Host)` (or `run_blocking(config)`,
which builds a multi-threaded runtime and a default `Host` on it with
`HostBuilder::with_handle`):

1. **Socket directory.** `prepare_socket_dir` (mode 0700, owned by us).
2. **Single instance.** An advisory lock (std `File::try_lock`, i.e. `flock`)
   on the socket path with a `.lock` extension (`daemon.lock` next to the
   default `daemon.sock`). The holder writes its pid into it. If the lock is
   held, `run` fails with `DaemonError::AlreadyRunning { pid }` and never
   touches the socket. The OS drops the lock when the process dies, so a
   crash leaves no stale lock; the file itself stays.
3. **Stale socket.** Only after taking the lock, an existing socket file is
   removed (its daemon must be dead). Then bind, and chmod the socket 0600.
4. **Serve** with `serve_with_config`, the `Host` as `Arc<dyn Backend>`.
   `ServerConfig::stats` (`ServerStats`) exposes the live client count.
5. **Background tasks:**
   - **File watcher** (`notify`, FSEvents on macOS, inotify on Linux). Each
     open workspace root is watched recursively. `WorkspaceOpened` events
     (plus a 1 s reconcile, which also unwatches closed workspaces) add
     roots. Raw events are batched for 100 ms from the first one, then
     applied on the blocking pool: a changed `.toml` is reloaded with
     `Workspace::reload_file` under the workspace's write lock.
     `.dispatcher/`, `.git/`, atomic-write temp files (`.<name>.tmp-*`) and
     non-toml files are ignored; a directory event under `requests/` or
     `environments/` reloads every file loaded from or now in it.
     - An event is emitted only if the reload changed what is loaded: the
       request's revision (`RequestChanged`), or the environment or manifest
       value (`WorkspaceChanged { workspace_id, path }`). The daemon's own
       saves already updated memory and emitted their event, so the watcher
       stays silent for them: no duplicates.
     - Not covered: `folder.toml` (folders aren't loaded yet) and
       `.dispatcher/local.toml` (per-user, ignored on purpose).
   - **Job GC.** Finished jobs are forgotten `job_retention` (default 1 h)
     after they finish (`JobManager::remove_finished_before`).
   - **Idle timer.** With no connected clients and no queued or running
     jobs for `idle_timeout` (default 30 min, `None` = never), the daemon
     exits.
   - **Signals.** SIGINT and SIGTERM exit cleanly; SIGHUP is ignored so a
     daemon started from a terminal survives it closing.
6. **Exit** (signal, `daemon.shutdown`, idle): the server stops accepting
   and cancels in-flight non-detached requests; then running jobs are
   cancelled (logged at info, 2 s grace), and the socket file is removed.

**Spawning.** `dispatch daemon start` (and any command that auto-starts the
daemon, through `dispatcher_cli::daemon_spawn::connect_or_start`) runs
`<current exe> daemon run --detached --socket <path>` in its own process
group (`process_group(0)`; `setsid` would need `unsafe` in `pre_exec`), with
stdin/stdout on `/dev/null` and stderr appended to the log file. It then
waits up to 5 s via `connect_or_spawn`. A reaper thread waits on the child
so a long-lived parent (the app) never keeps a zombie.

**Logging.** `tracing` to stderr in the foreground. Detached, to the socket
path with a `.log` extension (`daemon.log`), truncated once it passes
10 MiB. `RUST_LOG` overrides `-v`.

### Wire protocol

`dispatcher-protocol` depends only on `dispatcher-core`.

- **Framing.** One JSON-RPC 2.0 message per line. A message is capped at
  64 MiB on both sides. An oversized request gets a `-32004` error with
  `id: null` and the server skips to the next line. A response that would be
  oversized is replaced by a `-32004` error for its id. Batches aren't
  supported.
- **Handshake.** `initialize` must be the first request (anything else gets
  `-32001`), and it can't be sent twice (`-32002`).
  - `protocol_version` is a major version, and any value other than the
    server's is rejected with `-32003`. Additive changes don't bump it.
  - The connection's `Caller` comes from `client.kind` and `client.name`:
    `ui`, `cli` and `mcp` map to the variant of the same name, `agent` maps to
    `Agent { session: name }`, and `other` maps to
    `Mcp { client: "other:<name>" }`, the least trusted caller.
  - Every invocation on the connection runs as that caller. There is no way
    to pass another caller.
- **Concurrency.** Every request runs on its own task, so responses can
  arrive out of order and are matched by id.
  - When a connection closes, its in-flight `actions.invoke` calls are
    cancelled. Detached jobs keep running.
  - `$/cancelRequest { id }` cancels a single call.
- **Errors.** Standard JSON-RPC codes are used, plus `-32000`, whose `data` is
  the `ActionError` `{ code, message, details? }`.
- **`Backend` trait.** Clients program against `Backend`.
  - `RegistryBackend` (registry + `Spawner`) and `Client` implement it, and
    the host will too. `serve(listener, Arc<dyn Backend>, shutdown)` exposes
    any implementation on a socket.
  - Every method returns a `'static` `BoxFuture`, including `jobs` and
    `spawn_job`. Over the socket each call is a round trip, and a sync
    signature would block a thread (fatal on GPUI's executor).
  - In-process implementations return ready futures.
- **Socket path.**
  - `$DISPATCHER_SOCKET` takes priority if it is set.
  - Otherwise the path is `~/Library/Application Support/dispatcher/daemon.sock`
    on macOS and `$XDG_RUNTIME_DIR/dispatcher/daemon.sock` on other Unix.
  - If the path is unavailable or longer than 103 bytes (the `sun_path`
    limit), it falls back to `<tmp>/dispatcher-<uid>/daemon.sock`.
  - `prepare_socket_dir` creates the directory with mode 0700. It refuses a
    directory owned by someone else.
  - `connect_or_spawn(path, spawn)` connects. If that fails, it calls `spawn`
    and retries with backoff for about 5 s.

| method | params | result |
|---|---|---|
| `initialize` | `{ protocol_version, client: { name, kind: ui\|cli\|mcp\|agent\|other, version } }` | `{ protocol_version, server: { name, version, pid }, capabilities: { events, detach, cancel_request, max_message_bytes }, caller }` |
| `actions.list` | none | `[ActionSpec]` |
| `actions.invoke` | `{ action, input?, detach? }` | the output (or a `-32000` error); `{ job_id }` if `detach` |
| `jobs.list` | none | `[Job]` |
| `jobs.get` | `{ job_id }` | `Job` or `null` |
| `jobs.cancel` | `{ job_id }` | `{ cancelled }` |
| `events.subscribe` | `{ types?: [event type] }` (a repeat replaces the filter) | `{}` |
| `events.unsubscribe` | none | `{}` |
| `daemon.status` | none | `{ server, uptime_ms, clients, open_workspaces, jobs_running }` |
| `daemon.shutdown` | none | `{}`, after which the server stops |
| `$/cancelRequest` (client notification) | `{ id }` | none |
| `event` (server notification) | an `Event`, `{ "type": ..., ... }` | none |
| `events.lagged` (server notification) | `{ missed }` | none |

The last notification goes to a subscriber that reads too slowly. Once its
outgoing queue fills, the broadcast channel drops events for it, and it gets
`events.lagged` instead of being disconnected.

## 3. Async model

- **The core is runtime-agnostic.** It uses `futures` for boxed futures and
  `tokio::sync` for its channels; `tokio::sync` works without a tokio runtime.
- **HTTP and later modules use tokio**, because reqwest, hyper, rmcp and bollard
  all need it.
- **The host owns one multi-threaded tokio runtime.** It exposes
  `Host::invoke(...)`, which spawns on that runtime and returns a future that
  any executor can await.
  - `HostBuilder::with_handle(Handle)` uses an existing runtime instead (the
    daemon, async tests); the host then never shuts it down.
  - An owned runtime is shut down with `shutdown_background` when the last
    `Host` clone drops. That never blocks, so it is safe even inside an async
    task, and pending `invoke` futures resolve to `cancelled`.
  - The work runs whether or not the returned future is polled. Dropping the
    future doesn't cancel it; pass a `CancellationToken` in the `Invocation`.
  - Handlers do small synchronous file I/O (workspace load and save). On a
    multi-threaded runtime, local actions (side effect `read` or `write`, not
    `long_running`) run on tokio's blocking pool, via `spawn_blocking` plus
    `Handle::block_on`. `external` and long-running actions, and every
    background job, run as ordinary tasks.
  - Jobs use `TokioSpawner`, the host's `Spawner`.
- **GPUI runs its own executor, not tokio.** The app calls host actions from
  `cx.spawn` and awaits the returned future. The future is a oneshot receiver,
  so awaiting it doesn't depend on which runtime polls it. Results come back
  into entities through `this.update(cx, …)`. A spike verified this bridge with
  gpui 0.3.0.

## 4. Action registry

```rust
pub enum SideEffect { Read, Write, External }   // External = leaves the machine (network, browser, containers)

pub struct ActionSpec {
    pub id: ActionId,               // "request.send"; dotted, namespace first
    pub title: String,              // "Send Request" (palette label)
    pub description: String,        // for agents / MCP tool descriptions
    pub side_effect: SideEffect,
    pub long_running: bool,         // hint: run as a background job
    pub input_schema: serde_json::Value,   // JSON Schema 2020-12, generated by schemars
    pub output_schema: serde_json::Value,
}

/// Typed definition; most actions are written this way.
pub trait Action: Send + Sync + 'static {
    const ID: &'static str;
    const TITLE: &'static str;
    const DESCRIPTION: &'static str;
    const SIDE_EFFECT: SideEffect;
    type Input: DeserializeOwned + JsonSchema + Send + 'static;
    type Output: Serialize + JsonSchema + Send + 'static;
    fn run(&self, cx: ActionContext, input: Self::Input) -> BoxFuture<'static, Result<Self::Output, ActionError>>;
}
```

- **Title and description are consts**, like the id. They are static text,
  and consts let `ActionSpec::of::<A>()` build the spec without an instance.
- **Schemas are inlined.** schemars runs with `inline_subschemas = true`, so a
  root schema has no `$ref` or `$defs` (only recursive types keep `$defs`).
  MCP clients and LLM tool APIs often don't resolve references. Input schemas
  use the deserialize contract and output schemas the serialize contract. An
  input schema's root must be `"type": "object"` (an MCP `inputSchema`), and
  registration rejects anything else.
- **`ActionContext`** gives a handler the shared `Services` (a type map of
  `Arc<dyn Any + Send + Sync>` filled while the registry is built;
  `cx.service::<T>()` returns `internal` when one is missing), the `Caller`,
  the event bus and a `CancellationToken` (a `tokio::sync::watch` flag).
- **Building.** `Registry::builder().service(x).policy(p).audit(a).events(bus)`,
  then `register(action)` / `register_dynamic(spec, handler)` on the builder,
  then `build()`, which returns an immutable `Arc<Registry>`. Duplicate ids,
  bad ids and schemas that don't compile are `RegistryError`s. Validators are
  compiled once, at registration.
- **Two ways to register.** `registry.register(impl Action)` covers typed
  actions. `registry.register_dynamic(spec, handler)` covers actions whose
  schema is only known at runtime: MCP client tools and WASM plugins.
  - Either way the registry stores `Arc<dyn ErasedHandler>`, which maps a JSON
    input to a JSON output.
- **Runtime actions (M2).** The built table is fixed, but `Registry` also has
  a small runtime table behind a `std::sync::RwLock` (held only for map
  operations, never across an await) for actions that come and go after
  `build()`, i.e. MCP client tools:
  - `register_runtime(spec, handler)`, `unregister_runtime(id) -> bool`, and
    `replace_runtime(prefix, actions)`, which atomically swaps every runtime
    action whose id starts with `prefix` (one MCP server's tools). The checks
    are the builder's; an id held by a built or runtime action is a
    `Duplicate`, and on any error nothing changes. Built actions can't be
    removed or shadowed: lookups check the built table first.
  - Each change emits `Event::ActionsChanged { added, removed }` (a changed
    spec is in both lists; a replace that changes no spec only swaps handlers
    and emits nothing). Clients re-fetch the action list on it; Dispatcher's
    own MCP server turns it into `notifications/tools/list_changed`.
  - `specs()` and `spec(id)` return owned `ActionSpec`s (both tables, sorted),
    since the runtime table may change while a caller holds the list.
    `runtime_ids()` lists the runtime ids. In-flight invocations keep the
    entry they looked up.
- **One dispatch pipeline.** `Registry::invoke(Invocation { action, input, caller })`
  runs these steps:
  1. Look up the action.
  2. Validate the input against its schema with `jsonschema` (no default
     features).
  3. Ask the **approval policy**. `Caller` is `Ui{client}`, `Cli{client}`,
     `Agent{session}` or `Mcp{client}`. Every variant names its client,
     because one long-lived daemon serves many app windows, CLI processes and
     MCP clients. The policy sees the caller, the spec and the input, and returns
     `Allow`, `Deny(reason)` or `Ask(prompt)`. On `Ask`, the registry waits
     on the `ApprovalBroker` service if one is installed (§8b); without one,
     `Ask` becomes an `approval_required` error.
     - The core's `DefaultPolicy` allows `Ui` and `Cli` and denies everything
       else. The host installs `InteractivePolicy` instead (§8b).
  4. Run the handler.
  5. Emit `Event::ActionCompleted` / `ActionFailed`.
  6. Append to the **audit sink** (a trait; a no-op by default, the daemon's
     JSONL file in §8b). Every invocation is recorded, including failures at
     any step. The input is recorded unredacted, so a sink that persists
     records must mask sensitive fields itself (`action::redact`).

  In debug builds the handler's output is also validated against the output
  schema; a mismatch is an `internal` error.
- **Typed convenience.** `registry.invoke_typed::<SendRequest>(input, caller)`
  (and `host.call::<SendRequest>(input)` on top of it) serializes the input
  and goes through the same pipeline, so Rust callers can't bypass validation,
  policy or audit.
- **Errors.** `ActionError` has a stable `code`, a `message` and optional
  `details: Value`. Codes are `not_found`, `invalid_input` (details: a list of
  `{path, message}`), `denied`, `approval_required`, `failed`, `cancelled`,
  `transport`, `internal`, `unsupported` and `conflict` (details:
  `{id, current_revision}`). Agents and MCP get the same structured error.
- **Cancellation.** Every `Invocation` carries a `CancellationToken`. The
  registry races the handler future against it and drops the future on
  cancellation (`cancelled` error). Handlers can also await `cx.cancelled()`.
- **Jobs.** `Registry::spawn_job(invocation, &spawner)` returns a `JobId` at
  once and runs the same pipeline in the background.
  - The core stays runtime-agnostic: the `Spawner` trait
    (`fn spawn(&self, BoxFuture<'static, ()>)`) is implemented by the host
    with tokio.
  - The `JobManager` (`registry.job_manager()`) tracks each job's state
    (`Queued | Running | Succeeded(Value) | Failed(ActionError) | Cancelled`),
    its caller and its timestamps, and offers `job(id)`, `jobs()`,
    `cancel(id)` and `remove_finished()`.
  - A handler reports through `cx.progress(ProgressUpdate { message, fraction })`
    and `cx.log(level, msg)`. These emit `JobProgress` / `JobLog` when the call
    runs as a job and do nothing otherwise.
  - `ActionSpec.long_running` (`const LONG_RUNNING` on the trait, default
    false) tells clients to prefer a job over awaiting the call inline.
- **Events.** The host has a `tokio::sync::broadcast` bus (capacity 1024).
  - The `Event` enum is `#[non_exhaustive]` and serializes as
    `{"type": "...", ...}` for the wire.
  - Events include `WorkspaceOpened{workspace_id, root}`,
    `RequestChanged{workspace_id, id}`,
    `ResponseReceived{workspace_id, request_id, response_id}`, `ActionCompleted{..}` /
    `ActionFailed{..}`, and `JobStarted` / `JobProgress` / `JobLog` /
    `JobFinished`.
  - The app subscribes to the bus and refreshes the views those events affect.
    This is also how the app picks up changes made by the agent or an MCP
    client later.
- **GPUI integration.** GPUI actions are Rust types registered at compile time,
  while ours are dynamic. They are bridged by one GPUI action:

  ```rust
  #[derive(Clone, PartialEq, Deserialize, JsonSchema, gpui::Action)]
  #[action(namespace = dispatcher)]
  struct Invoke { id: String, #[serde(default)] input: Option<Value> }
  ```

  - A keymap entry can then bind any registry action:
    `["dispatcher::Invoke", {"id": "request.send"}]`.
  - The palette lists the registry's actions together with a few UI-only GPUI
    actions, such as toggling the sidebar or focusing the URL bar. Those
    UI-only actions are not agent-callable, by design.
  - The UI fills an action's input from the current selection, for example the
    active request id for `request.send`.

### M1 actions

All of these live in `dispatcher_core::actions`. `actions::register(&mut builder)`
installs the `Workspaces`, `ResponseStore`, `Transports` and `Arc<dyn SecretStore>`
services (keeping any the host inserted first) and registers them. The secret
store service is keyed by the type `Arc<dyn SecretStore>`, so the host installs
the keychain chain with
`builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(store))`; without one,
an empty `MemorySecretStore` is used (headless, tests).

| id                | effect   | input                                         | output                      |
|-------------------|----------|-----------------------------------------------|-----------------------------|
| `workspace.open`  | read     | `{ path }`                                    | `{ workspace: { id, name, root, default_environment, environments: [{key, name}], diagnostics }, tree }` |
| `workspace.list`  | read     | `{}`                                          | `{ workspaces: [{ id, name, root, request_count }] }` |
| `request.get`     | read     | `{ workspace?, id }`                          | `{ request, revision }`     |
| `request.create`  | write    | `{ workspace?, folder?, name, method?, url? }` | `{ id, request, revision }` |
| `request.update`  | write    | `{ workspace?, id, patch: RequestPatch, expected_revision? }` | `{ request, revision }` |
| `request.delete`  | write    | `{ workspace?, id, expected_revision? }`      | `{ id }`                    |
| `request.send`    | external, long-running | `{ workspace?, id, env?, vars?: {name: value}, overrides?: RequestPatch }` | `{ response_id, status, http_version, url, timing, body_size, redirects, duration_ms }` |
| `response.get`    | read     | `{ response_id? , workspace?, request_id? , body?: "none" \| "text" \| "base64", max_bytes? }` | response metadata + `body`, `body_encoding`, `body_size`, `body_truncated` |

- **Many workspaces.** The `Workspaces` service holds every open workspace,
  keyed by canonical root, each behind a `std::sync::RwLock` (no extra
  dependency; its `!Send` guards can't be held across an `.await`). Actions
  take `workspace: Option<String>`, an id (the manifest `id`) or a path. When
  it's omitted and exactly one workspace is open, that one is used; otherwise
  the error is `invalid_input` and lists the open workspaces.
- **Request handlers re-read the file first,** under the workspace lock, so
  outside edits (by hand, `git pull`, an agent editing files) are seen before
  a file watcher exists, and announced with `RequestChanged`.
- **`request.create` derives the id** as `folder/slugify(name)`, appending
  `-2`, `-3`, … on collision (a broken file on disk also counts).
- **`request.update` takes a patch, not the whole request.** Agents and the UI
  can then change one field without racing each other. With
  `expected_revision`, a stale revision is a `conflict` error carrying
  `current_revision`. Without it, the patch applies on top of what is on disk.
- **Field-by-field patches.** `RequestPatch` fields are all optional: `name`,
  `method`, `url`, `mode` and `body` replace; `settings` merges field by field
  (`null` resets one); `headers` and `query` take ops applied in order:
  `{op:"set", name, value, enabled?}` replaces every entry with that name in
  place of the first (headers match case-insensitively) or appends,
  `{op:"remove", name}` and `{op:"replace_all", items}`.
- **`request.send` lives in core,** not in `dispatcher-http`. It needs
  interpolation, secrets, workspaces and the response store, which are all
  core. The HTTP crate only provides `Transport` implementations and installs
  them into the `Transports` service (`builder.get_service::<Transports>()`).
- **`request.send` with overrides** sends a modified request without saving it,
  which agents need.
- **`request.send` steps.** Re-read the request file under the lock, apply
  `overrides` to the copy, build the `Scope` (`env`, `vars`, secrets) and
  release the lock; `prepare` (secrets are looked up here, outside the lock),
  pick the transport by mode, send with the invocation's cancel token
  (progress `sending`, `receiving`), store the response and emit
  `ResponseReceived`. Output `url` is the final URL with secrets masked
  (`PreparedRequest::redact`); the stored response's URLs and redirect hops
  are masked the same way, so `response.get` can't leak them. Environment
  files are not re-read before a send (only the request is).
- **`request.send` errors.** Missing variables: `invalid_input`,
  `details: { missing: [names] }` (every name at once). Unknown environment:
  `invalid_input`, `details: { environment, available: [keys] }`. Bad
  template or URL, `{{$env.X}}` not allowed: `invalid_input`. No transport for
  the mode, unsupported `{{$name}}`: `unsupported`. Transport failure:
  `transport`, `details: { kind }` (`dns`, `connect`, `tls`, `timeout`,
  `too_many_redirects`, `invalid_request`, `other`), message masked.
  Cancellation: `cancelled`. Secret store failure: `failed`. An HTTP 4xx/5xx
  is a successful send.
- **Responses.** The `ResponseStore` service keeps the last 20 per
  (workspace, request), ids time-ordered (ULID-like). `response.get` text mode
  is lossy UTF-8 (`body_encoding: "utf8" | "utf8_lossy"`), and truncation to
  `max_bytes` (default 1 MiB) never splits a character.

## 5. Workspace file format

TOML, one file per request:
- TOML has comments, readable diffs and multi-line strings, and serde supports
  it fully.
- It is the format Rust developers already use.
- Writes go through `toml_edit`, so a file that a user hand-edited keeps its
  comments and key order. Plain `toml` is used for reading.

Alternatives considered:
- **`.http` (JetBrains/VS Code REST Client):** no structure for environments or
  metadata. It will be offered as an import/export format.
- **Bruno `.bru`:** a custom grammar with no ecosystem tooling.
- **JSON / YAML:** JSON has no comments and noisy diffs; YAML has whitespace and
  typing pitfalls.

### Layout

```
my-api/
  dispatcher.toml            # workspace manifest (marks the root, like Cargo.toml)
  environments/
    dev.toml
    prod.toml
  requests/
    health.toml
    users/
      folder.toml            # optional: folder display name, ordering, defaults (later)
      list-users.toml
      create-user.toml
  .dispatcher/               # local, gitignored: response history, local overrides, audit log
    local.toml
```

**Request ids** are paths relative to `requests/` without the extension, such as
`users/create-user`.
- They are stable, readable, and easy for an agent to guess and type.
- Renaming a request means moving its file.
- File names are slugs; the display name lives inside the file.

### `dispatcher.toml`

```toml
format = 1                        # file-format version; readers reject unknown majors
name = "My API"
id = "0f6c2d7e-…"                 # stable workspace id, namespaces keychain entries
default_environment = "dev"

[vars]                            # workspace-wide defaults, lowest precedence
user_agent = "dispatcher"
```

### Request file (`requests/users/create-user.toml`)

```toml
name = "Create user"
method = "POST"
url = "{{base_url}}/users"
# mode = "direct"                 # direct | impersonated | in_page  (default direct)

[[query]]
name = "verbose"
value = "true"

[[headers]]
name = "Authorization"
value = "Bearer {{token}}"

[[headers]]
name = "X-Debug"
value = "1"
enabled = false                   # kept in the file, not sent

[body]
type = "json"                     # none | json | text | form | (multipart later)
content = '''
{
  "name": "Ada",
  "email": "ada@example.com"
}
'''

[settings]                        # all optional
timeout_ms = 30000
follow_redirects = true
```

**Headers and query params are arrays, not maps.** Order matters, duplicate
names are legal in HTTP, and arrays allow the per-entry `enabled` flag.

**JSON bodies are stored as text, not as TOML tables.** Text keeps the author's
formatting and key order, keeps `null` (which TOML can't express) and diffs like
the JSON people paste.

`form` bodies use `[[body.fields]]` entries with `name`, `value` and `enabled`.

### Environment file (`environments/dev.toml`)

```toml
name = "Development"

[vars]
base_url = "https://api.dev.example.com"

[secrets]
# Names only. Values live in the OS keychain under
#   service = "dispatcher:<workspace id>", account = "<env>/<name>"
token = { description = "API token for dev" }
```

### Saving and concurrent edits

- **Comment-preserving merge.** A save serializes the value with `toml`, parses
  that into a `toml_edit` document and merges it into the file's document:
  tables merge key by key (absent keys removed, new keys appended), changed
  scalars keep their old decor, unchanged values keep their exact text, and
  arrays of tables merge element-wise when the length is unchanged (otherwise
  they are replaced, keeping the comment above the first header). Saving an
  unchanged value is byte-identical.
- **Unknown keys are kept.** Keys the model doesn't know (hand edits, files
  from a newer version) survive saves: the merge only removes keys the type
  knows, a set derived per table from the type's JSON schema (`KnownKeys`,
  following `$ref`s, `items`, enum variants and map `additionalProperties`).
  Loading reports each unknown key as a `Diagnostic` with severity `warning`.
  One limit: when an array of tables changes length it is replaced, so unknown
  keys inside its entries are lost.
- **Multi-line strings** are written as `'''` literals when the content allows
  it (the `toml` serializer alone would pick `"""`).
- **Revisions.** Several clients (windows, CLI, agents) and hand edits can touch
  the same file. Every loaded request carries a `Revision`, a stable FNV-1a
  64-bit hash of its bytes on disk. `save_request(id, request, expected)`
  refuses with `Conflict { current }` when the file no longer has the
  `expected` revision; `None` writes unconditionally (create).
  `Workspace::reload_file(path)` refreshes one entry for a file watcher.
- **Broken files don't block a workspace.** A request or environment file that
  fails to parse becomes a diagnostic (path, line, column) and is skipped. A
  missing or invalid `dispatcher.toml` is an error.

### Interpolation

**Syntax.** `{{ name }}`, with whitespace around the name allowed. Write `\{{`
for a literal `{{` (the only escape). Names match `[A-Za-z_][A-Za-z0-9_.-]*`;
an unterminated `{{` or an invalid name is an error with its byte position.
The `$` prefix (as in `{{$uuid}}`, `{{$timestamp}}`, `{{$env.HOME}}`) is
reserved for built-in dynamic values; M1 parses it and reports "unsupported",
except `{{$env.NAME}}`, which reads the process environment only when the
`Scope` allows it (off by default). `core::interpolate::parse` returns
segments with byte ranges, so the UI can highlight variables.

Values are inserted verbatim: they are not interpolated recursively (a var
whose value is `{{x}}` produces `{{x}}`) and not JSON-escaped. JSON bodies
are not validated before sending; the editor shows JSON errors.

**Where it applies.** Interpolation runs on the URL, query, headers, body
content, form fields and auth (later). It happens in one place,
`core::interpolate::prepare(request, scope) -> PreparedRequest`, before the
transport is called, so every transport sees fully resolved values.

**Strict by default.** Any unresolved variable fails `prepare` with a list of
every missing name, never a request sent with `{{token}}` in it.

**Precedence, highest first:**
1. Invocation vars: CLI `--var k=v`, `request.send.vars`, agent overrides.
2. `.dispatcher/local.toml` `[vars]`: per-developer, gitignored.
3. Environment secrets: keychain, or env var `DISPATCHER_SECRET_<NAME>` for CI.
4. Environment `[vars]`.
5. Workspace `[vars]`.

The environment is the one passed in, else the manifest's
`default_environment`, else none; an unknown environment name is an error.
Only secrets the environment declares are looked up, lazily (only names a
request uses, so the keychain prompts only when needed). A declared secret
with no stored value doesn't resolve: lookup falls through to the lower
layers, and if nothing defines it, it is missing (never an empty string).

**Secret masking.** Secret values are wrapped in a `Secret` type. Its `Debug`
and `Display` are redacted, and `PreparedRequest.secret_values` lists every
secret value that went into the request, so the UI, logs and the agent can
mask them as `••••` (`PreparedRequest::redact`).

### Secrets

Core defines `trait SecretStore { get, set, delete }` (plus `is_writable`),
keyed by `SecretKey { workspace_id, environment, name }`. Core ships
`MemorySecretStore`, `EnvSecretStore` (read-only; `DISPATCHER_SECRET_<NAME>`
with the name uppercased and non-alphanumerics replaced by `_`) and
`ChainSecretStore` (first hit wins; writes go to the first writable store).
Listing is left out: keychains can't enumerate reliably, and the environment
file already declares the names. The host installs
the platform store through `keyring-core` 1.x and the per-platform crates
(`apple-native-keyring-store`, `zbus-secret-service-keyring-store`,
`windows-native-keyring-store`). We don't use the `keyring` crate's `v1`
feature, because it installs the platform store itself and blocks mock
injection.

Fallback chain: the OS keychain, then `DISPATCHER_SECRET_*` env vars (CI, where
there is no keychain). Tests use `keyring_core::mock::Store` or an in-memory
`SecretStore`.

How the host does it (`dispatcher-host`, `keychain.rs`):
- `KeychainSecretStore` holds an explicit `Arc<keyring_core::CredentialStore>`
  and creates entries with `Entry::new_in_store`. It never sets keyring-core's
  process-wide default store, so tests pass `mock::Store` to
  `KeychainSecretStore::with_store`.
- The platform store is chosen by `cfg(target_os)`: `apple-native-keyring-store`
  (feature `keychain`, login keychain), `zbus-secret-service-keyring-store`
  (feature `rt-tokio-crypto-rust`, so no OpenSSL) and
  `windows-native-keyring-store`. Other OSes get no keychain.
- A missing entry is `Ok(None)`; deleting a missing entry is not an error.
  Other errors become `SecretError::Backend`, built from keyring's `Display`,
  which never includes the secret bytes.
- If the platform store can't be opened (for example, headless Linux with no
  D-Bus Secret Service), the host logs a warning and uses an env-only chain:
  reads work through `DISPATCHER_SECRET_*`, and writes fail with
  `NoWritableStore`. It never panics.
- Keychain calls block (a D-Bus round trip, an unlock prompt). Inside a
  multi-threaded tokio runtime they run under `block_in_place`; inside a
  current-thread runtime they run on a scoped thread. This also keeps the
  Linux store's own internal tokio runtime from being started inside ours.
- The store is the registry service keyed by the type `Arc<dyn SecretStore>`
  (`builder.insert_service::<Arc<dyn SecretStore>>(..)`); `request.send`
  reads it with `cx.service::<Arc<dyn SecretStore>>()`.

Browser cookies (M3) go in the same store, scoped per domain.

### Responses

Responses are kept in memory by the host: the last N per request, with bodies
stored as `bytes::Bytes`.
- Bodies over 1 MiB are kept, but the UI renders them virtualized and
  `response.get` truncates them unless asked otherwise.
- Persisting history to `.dispatcher/history/` (JSONL plus body files) is
  deferred until after M1. It is designed in now, so that `response_id` is a
  ULID that stays stable across restarts.

## 6. HTTP engine and send modes

```rust
pub trait Transport: Send + Sync {
    fn mode(&self) -> SendMode;     // Direct | Impersonated { profile } | InPage { target }
    fn send(&self, req: PreparedRequest, cancel: CancellationToken) -> BoxFuture<'static, Result<Response, TransportError>>;
}
```

- **Placement and dispatch.** `Transport` lives in core. Modules register
  transports by mode, and `request.send` picks one from the request's `mode`.
  M1 registers Direct only; any other mode returns `unsupported_mode`.
- **Direct mode** is built on `reqwest` 0.13 with its default rustls and
  platform verifier, plus HTTP/2 and gzip/brotli/zstd decompression.
  Decompression can be toggled so the raw response stays viewable.
  - Redirects follow the request's `follow_redirects` setting (limit 10).
  - `DirectTransport` turns reqwest's redirects off (`Policy::none()`) and
    follows them itself, one hop at a time. A shared redirect-policy closure
    can't tell concurrent requests apart; following by hand gives exact
    per-request hops and lets one pooled client serve both settings.
  - It follows the same rules as reqwest and browsers. 301/302/303 become `GET`
    (`HEAD` stays) and drop the body and its content headers. 307/308 keep the
    method and body. A cross-origin hop (scheme, host or port) strips
    `Authorization`, `Proxy-Authorization`, `Cookie`, `Cookie2` and
    `WWW-Authenticate`. A redirect without `Location`, and other 3xx, is the
    final response. The 11th redirect fails with `too_many_redirects`.
  - `timeout_ms` bounds the whole send: all hops plus the final body.
  - The default `User-Agent` is `dispatcher/<version>`, added only if the
    request has none. Decoded bodies are capped at 512 MiB by default (`other`).
  - **Error mapping**, checked in this order:

    | reqwest error | `TransportErrorKind` |
    |---|---|
    | `is_timeout()` | `timeout` |
    | `is_builder()`, bad URL/scheme/method/header | `invalid_request` |
    | `is_dns()` | `dns` |
    | a `rustls::Error` in the cause chain (looking inside `io::Error`s), else the innermost message mentions tls/certificate/handshake | `tls` |
    | `is_connect()` | `connect` |
    | redirect limit | `too_many_redirects` |
    | cancellation token fired | `cancelled` |
    | anything else, body over the cap | `other` |

    Error messages have the request's secret values masked, because reqwest
    puts the URL in its messages.
- **Timing.** reqwest has no per-phase timing API, and connection pooling makes
  per-request phase timing ambiguous anyway.
  - M1 records `total`, `ttfb` (until headers) and `download` (body). With
    redirects, `ttfb` runs from the first hop's start to the final response's
    headers.
  - The `Timing` struct has optional `dns`, `connect`, `tls` fields, already in
    the model, so the UI and the format are ready.
  - A later "trace" path fills them by opening a fresh connection with
    `hyper-util`, `tokio-rustls` and the `hyper` conn handshake: the
    Postman-style waterfall.
- **Impersonated** (M4) uses `wreq` 0.16 with `wreq-util` 0.2 emulation profiles.
  - It goes behind the cargo feature `impersonate`, off by default.
  - Its BoringSSL source build needs cmake, libclang and perl, and wreq's MSRV
    is 1.98.
  - Its API is not reqwest's, so it gets its own `Transport` implementation.
  - Cookies come from the keychain-backed, per-domain-consented jar.
  - Use wreq-util 0.2, never 0.1 (0.1 was GPL-3.0).
- **In-page** (M3) is implemented by `dispatcher-browser`, which registers a
  transport. It sends `PreparedRequest` to the extension or to CDP and runs
  `fetch` inside the page.

## 7. Desktop app (GPUI)

- **Dependencies.**
  - `gpui = "=0.3.0"` and `gpui_platform = "=0.3.0"` from crates.io, with the
    features `font-kit`, `wayland`, `x11` and `runtime_shaders`. Pinned exactly
    because GPUI is pre-1.0 and breaks between minors.
  - `runtime_shaders` avoids needing the Xcode Metal Toolchain at build time;
    gpui-component enables it anyway. We'll revisit precompiled shaders for
    release builds.
- **Toolchain.** GPUI tracks the latest stable Rust, so `rust-toolchain.toml`
  pins `1.100.0` and is bumped together with gpui.
- **Widgets: `gpui-component`.** It provides input, a code editor with
  tree-sitter JSON, tree, virtual list, tabs, resizable panes, select, command
  palette, themes and notifications. Writing a code editor ourselves would take
  weeks.
  - The crates.io release 0.13.0 is built on `gpui-pre`, a different GPUI copy
    that won't link with gpui 0.3.0. Its `main` migrated to the official
    gpui 0.3.0 on 2026-12-10. We use a git dependency pinned to a main
    revision and move to crates.io 0.14 when it ships.
  - Only the `tree-sitter` feature is enabled; the full grammar set adds tens of
    MB.
  - It ships breaking releases weekly, so all use of it stays inside
    `dispatcher-app/src/ui/`, which keeps the blast radius small.
- **Backend.** `DispatcherApp` holds an `Api`: an `Arc<dyn Backend>` plus the
  window's `Caller::Ui`. The app **prefers the daemon** (M2, resolves #11,
  "live updates without a daemon"). `Api::connect` runs before the event
  loop and picks, in order:
  1. embedded, if `DISPATCHER_NO_DAEMON` is set (to anything but `0`);
  2. a daemon that answers on `default_socket_path()` (client kind `ui`,
     800 ms budget, on a small tokio runtime of its own that drives the
     client);
  3. a daemon it starts: `dispatch --socket <path> daemon start`, with the
     `dispatch` binary found next to the app's executable (an app bundle,
     or the cargo target dir), else on `PATH`; own process group, reaped by
     a thread; `connect_or_spawn_with` polls the socket for up to 6 s;
  4. an embedded `Host` with keychain secrets and
     `ApprovalMode::Interactive`: the app is a UI and answers approvals
     itself, so agent writes park for its cards instead of being denied.

  The app spawns the `dispatch` binary rather than linking
  `dispatcher-cli`'s `daemon_spawn`: depending on the CLI would pull clap,
  the daemon and the MCP server (rmcp, axum) into the app, and invert the
  thin-client layering. The daemon is the CLI's own code either way.
  Why the daemon first: approvals raised by MCP clients reach the window,
  CLI sends show up live, and `agent.run` jobs outlive the window. The
  status bar shows `daemon` or `embedded`, with the reason as a tooltip.
  - The UI never mutates state itself: every change is an `Invocation`
    through the backend.
- **Startup workspace.** The first CLI argument, else `DISPATCHER_WORKSPACE`,
  else the last opened workspace (remembered in
  `<config dir>/dispatcher/app.json`), else an empty state with an
  "Open Workspace…" button (native directory prompt). The startup workspace
  and its first request are read before the event loop starts, so the first
  frame shows them.
- **Structure.**
  - `DispatcherApp` (root): the backend handle, the open workspace summary,
    the environment select, the send in flight. It subscribes to backend
    events:
    - `RequestChanged` for the open workspace refreshes the tree
      (`workspace.open` again, coalesced) and tells the editor;
    - `ResponseReceived` for the open request (sent by the CLI, an agent,
      another window) loads it into the viewer.
  - `Sidebar`: the tree `workspace.open` returns, virtualized, with a
    "New request" button (`request.create`).
  - `RequestEditor`: method select, URL input, and tabs for query, headers
    (rows with enable checkboxes) and body (none / json / text / form).
    - Edits are debounced (400 ms) into `request.update`: a `RequestPatch`
      diffed against the last saved request (lists replaced whole) with
      `expected_revision`. The returned revision is kept.
    - A `conflict` reloads the request and shows "Request changed on disk;
      reloaded".
    - An external change never clobbers unsaved typing: while an edit is
      pending or a save is in flight, the reload waits until the save
      completes. A reload whose revision equals the editor's is a no-op, so
      the editor's own saves don't reset the inputs.
    - Sending while a save is pending passes the unsaved patch as
      `overrides`.
  - `ResponseViewer`: status, time and size; tabs for Pretty (JSON
    formatted on the background executor, shown in a read-only JSON editor;
    non-JSON bodies show the raw text), Raw and Headers. `response.get` is
    called with `body: "text"` and `max_bytes` 2 MiB; a truncated body shows
    a notice. Send errors are rendered readably (missing variables by name,
    transport errors by kind).
  - `CommandPalette`: lists `backend.specs()` (title, id, side effect) plus
    UI actions (Open Workspace, Toggle Sidebar, Focus URL), with our own
    fuzzy filter (gpui-component's `Command` with local filtering off). A
    chosen registry action gets `workspace`, `id` (for `request.*`),
    `request_id`, `env` and `path` from context. If required fields are
    still missing it opens a JSON input pre-filled with a skeleton of the
    schema's required properties. The result or error is a notification.
  - `ApprovalStack` (M2, `approvals.rs`): non-modal cards at the bottom
    right, one per pending approval from any caller. A card shows the caller
    (`Agent · <session title>`, `MCP client · <name>`), the action's spec
    title and id, the policy summary, the redacted input as pretty JSON
    (collapsed by default), a countdown to `expires_ms`, an optional deny
    reason, and **Allow once**, **Allow for session**, **Deny**. They call
    `approval.respond` as the window's `Ui` caller. Cards come from
    `ApprovalRequested` and from `approval.list` (at startup and whenever
    the event stream lagged), and leave on `ApprovalResolved`, whoever
    answered (another window, `dispatch approvals`, expiry); a `not_found`
    answer means someone was first and just drops the card. A status-bar
    badge shows the pending count and focuses the oldest card.
  - `AgentPanel` (M2, `agent_panel.rs`): a right-side resizable panel,
    toggled with ⌘I or the palette.
    - Header: a session select (`agent.sessions`, titles made unique),
      "New chat", "Set API key…", and the model (text, saved on Enter or
      blur) and effort select, both through `agent.configure`.
    - Transcript: gpui's variable-height `list` (virtualized, follows the
      tail). Rows come from `transcript.rs`, a pure reducer from agent
      events (or an `agent.session` view) to `User`, streamed `Assistant`
      markdown (gpui-component `TextView`, wrapped and selectable), a dim
      `Thinking` line, `Tool` cards (action, one-line input preview, then
      ✓/✗ with the summary; "waiting for approval" while an approval of
      that session and action is pending) and `End` notes. `refusal`,
      `max_tokens`, `max_iterations` and `cancelled` each get their own
      note; a failed job shows its `details.kind`, and `no_credentials`
      lists the setup steps (`ant auth login`, then `ANTHROPIC_API_KEY`,
      then the keychain) with a "Set API key…" button.
    - Prompt: a multi-line input; Enter sends, Shift-Enter is a newline,
      ⌘↵ also sends inside the panel. A send starts `agent.run { session,
      prompt, workspace: <open workspace id> }` as a **detached job**
      (`Backend::spawn_job`) so a long run survives; a new chat's session
      id is made by the app (a UUID) so the run's events can be matched
      before the job answers. Stop cancels the job. The job's end
      (`JobFinished`, or at once if it already finished when `spawn_job`
      answered) adds how the run ended.
    - The app config (`app.json`) remembers whether the panel was open and
      the session it showed. At startup that session, the session list, the
      agent config and `approval.list` are read before the event loop (like
      the workspace), so the first frame shows them: an occluded window may
      not redraw until it is uncovered (#16). Loading a session whose run is
      still going keeps its open tool calls running and re-applies pending
      approvals to them.
    - API key: a masked dialog calls `secret.set { workspace_id:
      "providers", environment: "api-key", name: "anthropic", value }`
      (the keychain entry `dispatcher:providers` / `api-key/anthropic` the
      agent reads first). The key is never shown or logged. Without the
      action (`not_found`) or a store that can save (`unsupported`) the
      dialog says "secret storage unavailable".
- **Keymap.** Defaults are defined in code as `KeyBinding`s: ⌘↵ is
  `dispatcher::Invoke { id: "request.send" }`, ⌘. cancels the send (through
  the invocation's `CancellationToken`), ⌘K / ⌘⇧P open the palette, ⌘B
  toggles the sidebar, ⌘L focuses the URL, ⌘O opens a workspace, ⌘I toggles
  the agent panel, ⌘⇧A toggles the prompt playground (§8c). In a focused
  approval card (context `ApprovalCard`) ⌘↵ allows once and ⌘⌫ denies; in the agent panel (`AgentPanel`) ⌘↵ sends
  the prompt. These nested contexts win over the app's ⌘↵. Ctrl replaces ⌘
  off macOS. A user keymap JSON file in the platform config directory loads
  later.
- **Large responses.** Pretty-printing and parsing run on the background
  executor. The viewer fetches at most 2 MiB of a body and says when it is
  truncated.
- **gpui-component notes.** `InputState::set_value` emits no `Change`
  event, which is what lets programmatic loads skip the save path.
  Notifications and dialogs need the window to be wrapped in `Root`, tests
  included.

## 8. CLI

```
dispatch run <TARGET>... [--env NAME] [--var k=v]... [--workspace DIR]
             [--fail-on-status 400] [--output human|json] [--parallel N] [--show-body]
dispatch init [DIR] [--name NAME]            # Workspace::init, then next steps
dispatch actions list [--json]               # id, side effect, title; --json: full specs
dispatch call <ACTION_ID> [--input JSON|-] [--detach] [--workspace DIR]
dispatch jobs list [--json] | get <ID> | cancel <ID>
dispatch daemon run [--idle-timeout SECS|never]   # the daemon, in the foreground
dispatch daemon start [--idle-timeout SECS|never] # in the background; no-op if running
dispatch daemon stop                         # daemon.shutdown, then wait for the socket to go
dispatch daemon status [--json]              # pid, version, uptime, clients, workspaces, jobs
dispatch agent [PROMPT|-] [--session ID] [--model M] [--effort E] [--provider anthropic|openai]
               [--workspace DIR] [--json]   # one turn; stdin; or a REPL on a terminal
dispatch agent login [--provider P] [--stdin] | logout [--provider P] | status
dispatch agent sessions [--json] | show <ID> [--json]
dispatch approvals [list [--json] | watch | allow <ID> [--session] | deny <ID> [--reason R]
                    | grants [--json] | revoke <GRANT_ID>]
dispatch prompt list [--json] | run <ID> [--var k=v]... [--env E] [--model M] [--json]
               | compare <ID> --model M --model M... [--var k=v]... [--json]   # §8c
dispatch eval list [--json] | run <ID> [--model M]... [--env E] [--concurrency N] [--json]
dispatch mcp inspect <SERVER> [--call TOOL [--args JSON]] [--wait-ms MS] [--json]
# global: --socket PATH (env DISPATCHER_SOCKET), --daemon | --no-daemon, -v/--verbose
```

- **Backend selection** (`backend::open_backend`, `BackendMode`; `-v` logs
  the choice as `backend: ...`):
  - default (`Auto`): embedded if `$CI` is set; else the daemon if one
    answers on the socket, so the app sees CLI sends live; else embedded.
    Auto never spawns a daemon: a one-shot command must not leave a
    background process behind.
  - `--daemon`: connect, or start the daemon and connect.
  - `--no-daemon`: always embedded.
  - The embedded host uses the default secret chain (keychain, then
    `DISPATCHER_SECRET_*`). `DISPATCHER_SECRETS=env` skips the keychain
    (CI, tests); `DISPATCHER_SECRETS=memory` uses an empty in-process store
    (tests of `secret.set`). `dispatch daemon run` honours the same
    variable (an auto-started daemon inherits it), so tests that go through
    a daemon never touch the keychain either; unset, the daemon uses the
    default chain.
  - `dispatch agent` defaults to the daemon (started if needed), because
    only a daemon has someone to answer approvals; see "`dispatch agent`"
    below. `dispatch approvals` only ever connects (exit 3 without a
    daemon).
- **Workspace discovery.** `--workspace DIR` (or a directory inside it),
  else walking up from the current directory to `dispatcher.toml`. It is
  opened with `workspace.open`; sends name it by root path, so several open
  workspaces in the daemon never make the choice ambiguous.
- **Targets.** A request id (`users/create-user`), a request file (any path
  to `requests/**/*.toml`) or a folder (`users`, `requests/users`, `.` for
  the whole workspace; recursive, in path order). Paths are resolved against
  the current directory first, then the workspace root; anything else is
  tried as an id or folder. Duplicates run once. An unknown target is a
  usage error listing up to five close matches (edit distance, same last
  segment, substring).
- **Sending.** Each request is one `request.send { workspace, id, env, vars }`
  (plus `response.get { body: "text", max_bytes: 65536 }` for `--show-body`).
  `--parallel N` runs up to N at once through `buffered(N)`, so results are
  printed in input order as soon as their predecessors are done. `--env` is
  checked against the workspace's environments up front.
- **Output.**
  - Human: `✓ 200 GET  users/list-users  123 ms  1.2 KB`, `✗ 500 ...`,
    `✗ ERR GET health  transport: connect: ...`, or
    `✗ ERR ... missing variables: token` with a hint naming `--var` and
    `DISPATCHER_SECRET_TOKEN`; then `N requests: a passed, b failed, c errored`.
    Colors via `anstream`/`anstyle`: only on a TTY, never with `NO_COLOR`.
  - JSON (`--output json`): one document,
    `{ results: [{ id, method, ok, status?, http_version?, url?, timing?, duration_ms?,
    body_size?, redirects?, response_id?, error?: ActionError, body?, body_truncated? }],
    summary: { total, passed, failed, errors, duration_ms, exit_code,
    fail_on_status, workspace, env, backend } }`. Errors before any send
    (no workspace, unknown target) are plain text on stderr.
- **Exit codes.**
  - `0`: every request got a status < `--fail-on-status` (default 400).
  - `1`: any request got a status ≥ `--fail-on-status`, or a transport (or
    other runtime) error.
  - `2`: a usage or workspace error: bad flags, no workspace, unknown target
    or environment, or a send that failed with `invalid_input`/`not_found`
    (missing variables, bad template). Wins over `1`.
  - `3`: the daemon is not running (`daemon status`, `daemon stop`, `jobs`
    without `--daemon`/`--no-daemon`, `approvals`).
  - `130`: cancelled with Ctrl-C (`agent`, `approvals watch`).
  - `dispatch agent`: `0` for `end_turn`; `1` for `refusal`, `max_tokens`,
    `max_iterations` or a failed run; `2` for usage errors and
    `no_credentials`; `130` for Ctrl-C.
- **`actions list` and `call`** make the CLI a complete headless client of the
  registry, and a fallback interface for agents before MCP exists.
  - `call` reads `--input` (or stdin with `-`; default `{}`). If the
    action's input schema has a `workspace` property and the input has none,
    the discovered workspace is opened and its root filled in.
  - Output is JSON, pretty on a TTY. Errors are the `ActionError` as JSON on
    stderr; exit 2 for `invalid_input` and `not_found`, else 1.
  - `--detach` starts a job (`spawn_job`) and prints its id. It needs the
    daemon (an embedded job would die with the process), so it is a usage
    error otherwise. `jobs list|get|cancel` manage jobs.
- **`init`** calls `Workspace::init` directly: creating a workspace has no
  action yet (nothing is open to act on). An existing workspace is exit 2.
- **`dispatch agent`** (`commands/agent.rs`, M2).
  - Modes: a PROMPT argument runs one turn; `-`, or no argument with stdin
    piped, reads the prompt from stdin and runs one turn; no argument on a
    terminal starts a REPL (`> `; a trailing `\` continues the line, `/new`
    starts a new session, `/exit` or EOF quits). REPL turns share a session.
  - Each turn: subscribe to events, then `spawn_job(agent.run { session,
    prompt, model?, effort?, provider?, workspace? })`. The CLI picks the
    session id (a fresh UUID unless `--session`), so it can filter events
    before the run reports it. `--workspace DIR`, else the workspace around
    the current directory, is opened with `workspace.open` and passed as the
    hint. The turn ends on `JobFinished` for that job (a 500 ms `job` poll
    backs it up after a lag), and the job's result is the output.
  - Output: `AgentDelta` text on stdout as it streams; `AgentThinking` dim on
    stderr; tool calls `→ request.create {short input}` and results `✓`/`✗
    summary` on stderr; then a footer on stderr (`end_turn · 1 tool call ·
    812 in / 58 out tokens · session <id>` and "continue with `dispatch agent
    --session <id>`"). `--json` prints only the `agent.run` output on stdout
    (stderr unchanged). `no_credentials` (`details.kind`) prints setup steps
    in order: `ant auth login`, `ANTHROPIC_API_KEY`, `dispatch agent login`.
  - Approvals: an `ApprovalRequested` whose caller is `agent:<this session>`
    is asked inline (`Allow request.create? [y]es once / [s]ession / [n]o:`)
    when stdin and stderr are terminals and the prompt didn't come from
    stdin; answered with `approval.respond` as `cli`. Otherwise a hint names
    the app, `dispatch approvals allow <id>` and `approvals watch`, and the
    turn keeps waiting. An `ApprovalResolved` from elsewhere drops the
    prompt. Stdin is read on a thread feeding a channel, so a prompt races
    Ctrl-C and remote answers.
  - Backend: the daemon, started if needed (`--daemon` is implied).
    `--no-daemon` builds the embedded host with `ApprovalMode::Interactive`
    when it can prompt (this process answers), else `NoResponder` (writes
    are denied at once); `backend::open_backend_with` takes the mode.
  - Ctrl-C: `cancel_job`, wait up to 2 s for the job to end (so the
    transcript is saved), print `cancelled`, exit 130. In the REPL a Ctrl-C
    during a turn does the same; at the prompt it exits 130.
  - `login [--provider anthropic|openai] [--stdin]` reads the key with
    `rpassword` (no echo) on a terminal, or one line from stdin when piped
    or with `--stdin`, and calls `secret.set { workspace_id: "providers",
    environment: "api-key", name: "<provider>", value }`, i.e. exactly the
    key `dispatcher_agent::credentials::secret_key` reads. `logout` calls
    `secret.delete`. Both use the default backend selection (daemon if
    running, else embedded). `status` prints the configured provider and,
    per provider, the model and which source `CredentialResolver` resolves
    (keychain, environment variable or `ant` profile) without the value,
    checked in this shell; exit 2 when the configured provider has none.
  - `sessions [--json]` (`agent.sessions`) prints id, age, turns, tokens and
    title; `show <ID> [--json]` (`agent.session`) prints the transcript.
- **`dispatch approvals`** (`commands/approvals.rs`, M2). Connects to the
  daemon only (exit 3 if none; never starts one). `list` (default) shows id,
  caller, action, time left and the redacted input; `allow <ID> [--session]`
  and `deny <ID> [--reason R]` call `approval.respond`; `grants` and `revoke
  <GRANT_ID>` wrap `approval.grants`/`approval.revoke`; `watch` lists what is
  pending, then prompts for each new `ApprovalRequested` like the agent's
  inline prompt until Ctrl-C (130), dropping prompts answered elsewhere: a
  terminal approval console for Claude Code using Dispatcher over MCP.
  `not_found` from `approval.respond` means already answered or expired.

## 8b. Agents, approvals and MCP (M2)

### Approvals

An agent or MCP client must never perform a write or external action that the
user didn't allow.

- **Policy.** `InteractivePolicy` replaces `DefaultPolicy` in the host.
  - `Ui` and `Cli` callers are allowed.
  - `Agent` and `Mcp` callers:
    - `read` actions are allowed;
    - `write` and `external` actions are **ask**;
    - `approval.*` actions are **always denied**, so no agent can approve itself;
    - `secret.*` actions are **always denied**, so no agent can plant or replace a stored credential.
  - Rules can be overridden in a user policy file.
- **`ApprovalBroker` service in core.** On `Ask`, the registry:
  1. parks the invocation;
  2. emits `Event::ApprovalRequested { approval_id, caller, action, summary, input (redacted) }`;
  3. waits for a decision.

  The decision comes from the `approval.respond` action: `allow_once`, `allow_session` (remembered for that caller and action until the daemon restarts) or `deny`. Pending approvals time out as denied, after 10 minutes by default. `approval.list` shows what is waiting.
- **Who can answer.** Any UI window, or `dispatch approvals`, can respond. Embedded mode with no UI denies at once with a message pointing to the app or the daemon. The app's own embedded fallback is `Interactive`, since its cards answer (§7).
- **Audit.** The daemon installs a JSONL audit sink at `<state dir>/dispatcher/audit.jsonl`. It records every `Agent` and `Mcp` invocation and every approval decision, with secret-redacted inputs.

#### Implementation (M2)

- **Broker.** `action::ApprovalBroker` lives in core and is installed as a registry
  service (`RegistryBuilder::approvals`). The policy still only returns
  `Ask(prompt)`; the registry hands the `Ask` to the broker when one is
  installed, otherwise it keeps returning `approval_required`, so embedded and
  headless use never blocks. The broker:
  1. allows at once if a session grant exists for (caller, action id);
  2. in `NoResponder` mode, denies at once ("approve it in the Dispatcher app or
     with `dispatch approvals` (both require the daemon)");
  3. otherwise stores a `PendingApproval { approval_id, caller, action, summary,
     input (redacted), created_ms, expires_ms }`, emits `ApprovalRequested`
     with the same fields, and waits for the first of: an answer, the
     invocation's cancellation (→ `cancelled`, entry removed) or the timeout
     (→ `denied`, "expired after 10 minutes without an answer");
  4. emits `ApprovalResolved { approval_id, caller, action, decision, by,
     reason }`. `decision` is `allow_once`, `allow_session`, `deny`, `expired`
     or `cancelled`; `by` is the responder's `Caller`, `null` for `expired`
     and `cancelled`.

  Core has no tokio runtime, so the timeout runs on a `Timer` trait; the host
  supplies tokio's timer (`ThreadTimer` is the fallback).
- **Host.** `HostBuilder::approvals(ApprovalMode::{Interactive, NoResponder,
  Disabled})`, default `NoResponder`; `approval_timeout(..)`, default 10
  minutes. The daemon uses `Interactive` and `FileAudit::open_default()`.
  `HostBuilder::policy(..)` still overrides the policy.
- **Actions** (core, registered by `actions::register`; `unsupported` when no
  broker is installed):
  - `approval.list` (read) → `{ approvals: [PendingApproval] }`
  - `approval.respond` (write) `{ approval_id, decision: "allow_once" |
    "allow_session" | "deny", reason? }` → `{ approval_id, decision, caller,
    action }`; `not_found` once answered, expired or cancelled.
  - `approval.grants` (read) → `{ grants: [{ grant_id, caller, action,
    granted_by, granted_ms }] }`
  - `approval.revoke` (write) `{ grant_id }` → `{ grant }`
- **Secret actions** (core, `actions/secret.rs`; for `dispatch agent login`
  and the app's provider settings):
  - `secret.set` (write) `{ workspace_id, environment, name, value }` (all
    required, non-empty strings: the three `SecretKey` fields, i.e. keychain
    service `dispatcher:<workspace_id>`, account `<environment>/<name>`) →
    `{ stored: true }`. Provider keys are `{ workspace_id: "providers",
    environment: "api-key", name: "anthropic" | "openai" }`.
  - `secret.delete` (write) `{ workspace_id, environment, name }` →
    `{ deleted: true }` (a missing value is not an error).
  - The value is never echoed: not in outputs, not in errors (a read-only
    store is `unsupported`, a keychain failure `failed`, both naming only
    the service and account), not in `Debug`. There is no `secret.get`.
  - `InteractivePolicy` denies `secret.*` to `Agent` and `Mcp` callers
    before any rule (like `approval.*`), and the agent never offers it as a
    tool. The MCP server still lists it (its exclusion list is
    `approval.*`/`agent.*`); calls are denied.
- **Clients answering approvals** (app, `dispatch approvals`): subscribe to
  events, show each `approval_requested`, call `approval.respond` as a `Ui` or
  `Cli` caller, and drop the prompt on `approval_resolved` (another window may
  have answered, or it expired). `approval.list` recovers the state after a
  reconnect.
- **Redaction.** `action::redact(&Value)` masks every string field whose key
  contains `token`, `secret`, `password`, `authorization`, `api_key` or
  `cookie` (case-insensitive) as `"••••"`, and the `value` of any
  `{ name, value }` pair whose `name` matches (headers, query parameters).
  `action::redact_action_input(action, &Value)` is the same, except that the
  input of an action in `SENSITIVE_ACTION_PREFIXES` (`secret.*`, whose
  `value` field the key rules can't recognize) becomes `"••••"` as a whole.
  Approval inputs (`PendingApproval`, `ApprovalRequested`) and the audit
  file use `redact_action_input`.
- **Audit file.** `dispatcher_host::FileAudit`: `<state dir>` is
  `dirs::state_dir()`, else `dirs::data_local_dir()`. One JSON line per
  `Agent`/`Mcp` invocation and per `approval.respond` call (`{ ts, caller,
  action, input, outcome, duration_ms }`), written by a background thread,
  mode 0600. At 20 MiB the file is renamed to `audit.jsonl.1` (replacing the
  previous one).

#### Policy file

`<config dir>/dispatcher/policy.toml` (`dirs::config_dir()`, e.g.
`~/Library/Application Support/dispatcher/policy.toml` on macOS,
`~/.config/dispatcher/policy.toml` on Linux). Read when the host is built;
restart the daemon after editing it. A file that doesn't parse is logged and
ignored, so the built-in rules apply.

```toml
# Rules are checked in order; the first match wins, then the defaults
# (read → allow, write and external → ask).

[[rule]]
caller = "mcp:claude-code"   # agent | agent:<session> | mcp | mcp:<client> | *
action = "request.*"         # an exact id, or a prefix ending in `*`; `*` alone matches all
decision = "allow"           # allow | ask | deny

[[rule]]
caller = "*"
action = "request.send"
decision = "ask"
```

- Rules only apply to `Agent` and `Mcp` callers (`*` means any of them); `Ui`
  and `Cli` are always allowed.
- `approval.*` and `secret.*` are denied to agents and MCP clients before
  the rules are read, so no rule can let an agent approve itself or write a
  stored secret.

### Built-in agent (`dispatcher-agent`)

The agent loop runs locally, on the Messages API:
- its tools are the user's local actions;
- approvals happen locally;
- it must work with local models.

Anthropic's Managed Agents (hosted loop and sandbox) could become an alternative backend later.

- **Providers.** A `Provider` trait, with streaming. Two implementations:
  - **Anthropic** — raw HTTP to `POST /v1/messages`, because there is no official Rust SDK. Defaults:
    - model `claude-opus-5-5`, adaptive thinking, streaming
    - `fallbacks: "default"` (with the `server-side-fallback-2026-07-01` beta)
    - `stop_reason: "refusal"` is handled
  - **OpenAI-compatible chat completions** — OpenAI, Ollama, LM Studio.
- **Credentials.** In this order:
  1. the keychain (`dispatcher:providers` / `<provider>`)
  2. `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`
  3. for Anthropic, the `ant auth login` profile, via `ant auth print-credentials --access-token`
- **Loop.** A manual tool loop over `Backend::specs()`. Action ids map to tool names (`request.send` → `request_send`), because API tool names can't contain dots. The registry validates each tool input against its schema. `agent.*`, `approval.*` and `secret.*` actions are never offered as tools.
- **Sessions.** Each run happens as `Caller::Agent { session }`, so policy, approvals and audit apply per session. Transcripts are stored as JSONL under the state dir.
- **Actions.**
  - `agent.run` is long-running, runs as a job, and streams `AgentDelta`, `AgentToolCall` and `AgentToolResult` events.
  - `agent.sessions`, `agent.session`, and `agent.config` (provider and model).

#### As built (M2)

- **Crate.** `dispatcher-agent` depends on core and protocol (for `Backend`), never on host. `register(builder)` installs the `AgentRuntime` service and the `agent.*` actions; `bind(&registry, spawner)` runs after `build()` and gives the runtime a `WeakRegistryBackend` (the registry, held weakly, since the registry owns the service). `HostBuilder` does both by default; `.agent(false)` turns the agent off. Tests use `register_with(builder, AgentOptions { sessions_dir, config_path, env })`.
- **`Provider` trait.** `stream(ProviderRequest { model, effort, system, tools, messages }) -> Stream<ProviderEvent>`, plus `user_message(text)` and `tool_result_messages(results)` that build provider-native messages. Events: `TextDelta`, `ThinkingDelta` (progress updates only), `ToolUseStart`, `ToolInputDelta`, `ToolUseComplete`, and a final `MessageStop { stop_reason, usage, message }`, where `message.native` is the assistant turn to append verbatim (thinking blocks and signatures included). Messages are kept as JSON values, so they replay byte for byte.
- **Anthropic request.** `anthropic-version: 2026-10-21`; `x-api-key`, or `Authorization: Bearer` for an `ant` token. `anthropic-beta: server-side-fallback-2026-07-01,thinking-display-updates-2026-08-18`. Body: `max_tokens: 64000`, `stream: true`, `thinking: {type: "adaptive", display: "updates"}`, `output_config: {effort}` (default `medium`), `tool_choice: auto` (forced choice is a 400 on Opus 5.5), `fallbacks: "default"`, `cache_control` on the system block and on the last tool, top-level `cache_control` for the conversation, and `eager_input_streaming: true` on every tool. Tools are sorted by name and the system prompt has no per-run data, so the prefix caches; the workspace hint goes into the user message. Consecutive user turns (a new prompt after a refused or cancelled turn) are merged.
- **Streaming and errors.** A small SSE parser. 429 (honouring `retry-after`), 5xx, 529 and an `overloaded_error` event that arrives before any output are retried twice with backoff; once output has streamed, a mid-stream `error` event fails the run. A 401 drops the cached credential (an `ant` token is fetched again once). Errors reach the caller as `failed` (or `transport`) with `details.kind` = `authentication`, `no_credentials`, `rate_limited`, `overloaded`, `api_error`, `stream_error`, `transport` or `invalid_response`. After a mid-output fallback, blocks before the last `fallback` block other than text are dropped from the replayed turn, and only tool calls after it run.
- **Stop reasons.** `refusal`: no tool runs, the partial turn is recorded for the UI but not replayed, and the run ends with `stop_reason: "refusal"`. `max_tokens` with tool calls: each call is answered with an `is_error` "not executed" result and the run stops. `pause_turn` continues. Max iterations (config, default 50) ends with `max_iterations`.
- **Tool calls.** One turn's calls run concurrently as `Caller::Agent { session }` with the job's cancel token; results keep the calls' order and go back in one user message (one `tool` message each for OpenAI). `ActionError`s become `is_error` results whose content is `{"error": {code, message, details}}`, so `approval_required` and `denied` reach the model as tool errors. Under `InteractivePolicy` the agent's reads run at once; a write or external call parks until a UI answers `approval.respond` (tested end to end in `dispatcher-host/tests/agent.rs`), and the embedded no-responder mode denies it at once. Unparseable input is an `is_error` result with `INVALID_JSON`. Results over 100 KB are cut with a note.
- **Credentials.** Keychain key `SecretKey::new("providers", "api-key", "<provider>")`, i.e. service `dispatcher:providers`, account `api-key/anthropic` (with the host's env fallback this also reads `DISPATCHER_SECRET_ANTHROPIC`). `ant` runs only if it is on `PATH`, with a 10 s timeout. OpenAI-compatible servers other than `api.openai.com` may have no key.
- **Config.** `<config dir>/dispatcher/agent.toml`: `provider`, `effort`, `max_iterations`, `[anthropic] model, base_url, fallbacks, thinking_display, eager_input_streaming`, `[openai_compat] model, base_url`. `agent.configure` edits it through `toml_edit`.
- **Sessions.** `<state dir>/dispatcher/agent/sessions/<id>.jsonl` (`dirs::state_dir`, else the local data dir). Lines: `meta {v, id, created_ms, provider, title}`, `user {ts, text, native}`, `assistant {ts, native|null, text, thinking[], tool_calls[{call_id, action, input (redacted)}], stop_reason, usage, model}`, `tool_results {ts, native[], results[{call_id, action, ok, summary}]}`, `run_end {ts, stop_reason, error}`. Lines are appended as they happen; tool calls left without results by a cancelled run get "not executed" results at the start of the next run. A session keeps its provider. One run per session at a time (`conflict`).
- **Actions as built.**
  - `agent.run` (external, long-running): `{session?, prompt, provider?: "anthropic"|"openai_compat", model?, effort?, workspace?}` → `{session, final_text, tool_calls, usage, stop_reason}`. Cancellation ends it with a `cancelled` error.
  - `agent.sessions` (read) → `{sessions: [{id, title, provider, created_ms, updated_ms, usage, turns}]}`; `agent.session` (read) `{session}` → the summary plus `entries` (`user`, `assistant`, `tool_result`, `run_end`).
  - `agent.config` (read) and `agent.configure` (write; a partial patch).
- **Events.** `AgentDelta {session, text}`, `AgentThinking {session, text}`, `AgentToolCall {session, call_id, action, input}` (redacted), `AgentToolResult {session, call_id, ok, summary}` and `AgentFinished {session, stop_reason}` (also emitted when the job is cancelled).

### MCP (`dispatcher-mcp`, rmcp 3.x)

- **Server.** It exposes `Backend::specs()` as MCP tools: read actions are annotated read-only, write actions as non-destructive edits (`*.delete` destructive), external ones open-world. Each MCP client is `Caller::Mcp { client }`.
  - Transports:
    - stdio: `dispatch mcp`, a proxy to the daemon that auto-starts it
    - streamable HTTP: served by the daemon on 127.0.0.1, with a bearer token stored in a 0600 file
  - `dispatch mcp config` prints client config snippets.
  - As built (M2) — see "MCP server as built" below.
- **Client.** External MCP servers are configured in the user config. Their tools are registered as dynamic actions `mcp.<server>.<tool>` with side effect `external`, so they always go through approval. The built-in agent can use them like any other action.
  - As built (M2) — see "MCP client as built" below.

### MCP server as built (M2)

`dispatcher-mcp` depends on core and protocol only. rmcp 3.13 with
`default-features = false` (no `chrono`, which has an advisory); features
`server`, `macros`, `base64`, `transport-io`, plus
`transport-streamable-http-server` in this crate. rmcp speaks MCP up to
`2025-11-25` with `initialize`, and `2026-07-28` (no handshake; client info in
each request's `_meta`). We read the client name with
`RequestContext::client_info()`, which covers both.

- **`DispatcherMcpServer`** implements rmcp's `ServerHandler` by hand
  (dynamic tools, no macros). One value per stdio connection or HTTP session.
  - **Tool names are action ids, unchanged** (`request.send`). The MCP tool
    name rules (SEP-986, rmcp's `tool_name_validation`) allow
    `A-Z a-z 0-9 _ - .`, 1–128 chars. `tools::tool_name`/`action_id` are the
    identity, kept as the one place to change it. (The built-in agent maps
    `.` → `_` because the Messages API forbids dots; MCP doesn't.)
  - **Tools** come from `Backend::specs()` on every `tools/list`, minus
    `approval.*` and `agent.*`. Description: `<title>. <description>`, plus
    "(writes files; requires user approval)" or "(sends network requests;
    requires user approval)". `inputSchema` is the input schema;
    `outputSchema` the output schema when its root is `type: object`.
    Annotations: read → `readOnlyHint`; write → `destructiveHint: false`
    except `*.delete`; external → `openWorldHint`. `title` = action title.
  - **Calls** run as `Caller::Mcp { client: clientInfo.name }` (`unknown` if
    absent). Success: `structuredContent` (when the output is an object) and
    the same output as pretty JSON text. An `ActionError` (including
    `approval_required`/`denied`) is a tool result with `isError: true` and
    text `<code>: <message>` + `details:` JSON, so the model can read it.
    Unknown or excluded tools are protocol errors (`-32602`).
  - **Cancellation.** rmcp cancels `RequestContext::ct` on
    `notifications/cancelled`; we cancel the invocation's token and return
    the action's `cancelled` error.
  - **Progress.** When the request has a progress token and the action is
    `long_running`, it runs as a job (`spawn_job` after `subscribe`) and each
    `JobProgress` becomes `notifications/progress` (fraction × 100 of 100, or
    a counter); the result is read from the finished job. Otherwise inline.
  - **Tool list changes.** The server advertises `tools.listChanged`. After
    a client's `initialized`, a task watches `Backend::subscribe` and sends
    `notifications/tools/list_changed` on every `ActionsChanged` that adds
    or removes an action this server offers (a lagged stream counts as a
    change); it ends when the client disconnects. Clients on `2026-07-28`
    without the `initialize` handshake don't get pushes yet.
  - **Not offered:** `approval.*`, `agent.*`, `secret.*`, and the MCP client
    tools `mcp.<server>.<tool>` (and, since M5, the inspector's `mcp.call`,
    `mcp.read_resource` and `mcp.get_prompt`, which reach the same servers) unless
    `DispatcherMcpServer::expose_mcp_client_tools(true)` (default false: a
    client such as Claude Code connected to Dispatcher would otherwise see a
    proxy of servers it usually runs itself). `mcp.servers`, `mcp.reload`
    and `mcp.server_tools` are offered.
  - **Backends.** A `BackendProvider` gives the backend for a client name:
    `SharedBackend` (in-process; the server sets `Invocation.caller`) or
    `PerClientBackend` (one lazily opened connection per client name).
- **stdio: `dispatch mcp`.** stdout is the MCP channel; all logs go to
  stderr (tested: stdout carries only JSON-RPC even at `-vv`).
  - Default: through the daemon, auto-started. The daemon fixes a
    connection's caller at the protocol `initialize`, so the proxy connects
    **lazily, on the first MCP request after `initialize`**, with
    `ClientInfo { kind: mcp, name: <MCP client name> }`
    (`daemon_spawn::connect_or_start_as`). A connection lost to the daemon
    (`transport` error starting with `daemon:`) is dropped and reopened on
    the next call.
  - `--no-daemon`: an embedded `Host`; writes and sends can't be approved
    there.
- **Streamable HTTP in the daemon.** `dispatch daemon run --mcp-http [ADDR]`
  (default `127.0.0.1:7377`) sets `DaemonConfig.mcp_http =
  Some(McpHttpConfig { bind, token_file })` and, unless `--idle-timeout` is
  given, disables the idle exit (HTTP clients hold no connection the idle
  timer could see). Auto-started daemons don't serve HTTP.
  - Loopback only: any other address fails the start. Port 0 picks a port;
    the daemon logs `mcp http listening addr=… url=…`.
  - The endpoint is `/mcp`: rmcp's `StreamableHttpService` (local session
    manager, one server per session over the daemon's `Host`, in-process)
    behind an axum middleware that answers 403 to an `Origin` that isn't
    `http(s)://localhost|127.0.0.1|[::1]` (any port), then 401 without
    `Authorization: Bearer <token>` (constant-time compare). rmcp's own
    `Host` allowlist (loopback names) stays on.
  - The token is 32 random bytes (hex) in `mcp-token` next to the socket,
    mode 0600, created on first start and reused. It is a file, not a
    keychain entry: the daemon must start headless, and the file is as
    private as the socket directory.
- **`dispatch mcp config [--client claude-code|claude-desktop|cursor|generic] [--http [--addr ADDR]]`**
  prints the snippet on stdout and where to paste it on stderr. stdio:
  `{ "mcpServers": { "dispatcher": { "command": <current exe>, "args": ["mcp"] } } }`;
  for Claude Code also `claude mcp add dispatcher -- <exe> mcp`. HTTP: URL
  plus the `Authorization` header from the token file; Claude Code gets
  `claude mcp add --transport http dispatcher <url> --header "Authorization: Bearer …"`.
  Claude Desktop's config file only launches stdio servers, so `--http`
  there points back to the stdio snippet.

### MCP client as built (M2)

`dispatcher_mcp::client` (rmcp features `client`,
`transport-child-process`, `transport-streamable-http-client-reqwest`). It
depends on core only; the host installs it.

- **Config** `<config dir>/dispatcher/mcp.toml` (`$DISPATCHER_MCP_CONFIG`
  overrides the path):

  ```toml
  [servers.github]                       # stdio: command, args, env, cwd
  command = "npx"
  args = ["-y", "@modelcontextprotocol/server-github"]
  env = { GITHUB_TOKEN = "{{secret:github_token}}" }

  [servers.docs]                         # http: url, headers
  url = "https://example.com/mcp"
  headers = { Authorization = "Bearer {{secret:docs}}" }
  enabled = true                         # default true
  side_effect_override = { search = "read" }   # tool → read | write | external
  ```

  - Exactly one of `command` and `url`. A bad entry (both, neither, unknown
    key) is that server's `failed` status with `invalid config: …`; the
    others still load. A file that isn't TOML is logged and ignored.
  - `side_effect_override` keys are the tool's name on the server (or its
    sanitized segment). Every other tool is `external`, so agents and MCP
    clients need approval for each call.
  - **Secrets.** `{{secret:NAME}}` in `args`, `env` values, `url` and
    `headers` values is read from the host `SecretStore` at connect time,
    key `SecretKey::new("mcp", "secrets", NAME)`: keychain service
    `dispatcher:mcp`, account `secrets/<NAME>` (macOS:
    `security add-generic-password -s dispatcher:mcp -a secrets/github_token -w`),
    or `DISPATCHER_SECRET_<NAME>` through the env fallback. A missing secret
    fails that server with a message naming both. Resolved values are kept
    out of `Debug` and masked in error messages. A secret in `args` is
    visible to other local users in `ps`; prefer `env`.
- **Action ids.** `mcp.<server>.<tool>`; each segment is mapped to
  `[a-z][a-z0-9_]*`: camelCase boundaries get `_`, ASCII letters are
  lowercased, every other character becomes `_`, a segment not starting
  with a letter gets `x_`, and segments are cut to 48 characters.
  Collisions within a server (sorted by tool name) get `_2`, `_3`, …; the
  handler keeps the original name. Two servers whose names map to the same
  segment: the second fails. `mcp.server_tools` shows the mapping.
- **Specs.** Title: the tool's title, else its name. Description:
  ``[MCP server `<server>`] <description>``. Input schema: the tool's
  `inputSchema`; a root without `type` gets `"type": "object"`, any other
  root type is skipped with a warning, and a schema that doesn't compile is
  dropped from the batch (the rest still register). Output schema `{}`.
- **Calls.** `call_tool_once` (so MRTR and task replies become
  `unsupported` errors instead of failing inside rmcp). `structuredContent`
  is returned as is; otherwise `{ text: <text blocks joined by \n>,
  content: [blocks] }`. `isError: true` → `failed` with the text as the
  message and `{server, tool, content}` details. A JSON-RPC error →
  `failed`; a dead connection → `transport`. Cancelling the invocation drops
  the future, and rmcp sends `notifications/cancelled`.
- **Lifecycle (`McpClients` service).** `client::register(builder, options)`
  adds the service and actions; `client::bind(&registry, handle)` after
  `build()` reads the config and spawns one task per enabled server. Nothing
  waits: `HostBuilder::build` returns at once.
  - A task resolves secrets, connects (30 s limit for spawn + `initialize`),
    lists the tools and `replace_runtime("mcp.<server>.", …)`. It re-lists
    on `tools/list_changed`. When the process exits or the connection or a
    re-list fails, its tools are removed, the status becomes `failed` with
    the error (plus the last stderr line), and it reconnects after a
    backoff of 1 s doubling to 60 s (reset after 30 s connected).
  - stdio children: `tokio::process::Command` wrapped by process-wrap with
    `KillOnDrop` and `ProcessGroup::leader()`; stderr is logged at debug.
    `McpClients::shutdown()` (the daemon calls it on exit) closes each
    connection (stdin, then SIGTERM, then SIGKILL, rmcp's sequence), waits up
    to 3 s, then SIGKILLs the process group. Dropping the service (the
    registry going away, e.g. an embedded host dropped) SIGKILLs every group
    at once. If the daemon is killed, children see stdin close.
  - The service holds the registry weakly; the registry holds the tool
    handlers (each an rmcp `Peer`), so nothing cycles.
- **Actions** (when MCP clients are enabled):
  - `mcp.servers` (read) `{wait_ms?}` → `{config_path, servers: [{name,
    action_prefix, kind: stdio|http, status: disabled|connecting|ready|failed,
    error, tool_count, pid, attempts, server_info}]}`
  - `mcp.reload` (write) `{wait_ms?}`: stop every server, re-read the file,
    start again → same output.
  - `mcp.server_tools` (read) `{server}` → `{server, tools: [{action, tool,
    title, description, side_effect}]}`; `not_found` lists the servers.
- **Enablement.** `HostBuilder::mcp_clients(bool)` (or
  `mcp_client_options(..)`), default off. The daemon turns it on;
  embedded hosts (`dispatch run`, `dispatch mcp --no-daemon`, the app
  without a daemon) don't spawn servers.
- **CLI.** `dispatch mcp servers [--json]` (in the daemon; without one, the
  config with `not_running`), `dispatch mcp reload` (exit 3 without a
  daemon), `dispatch mcp add NAME [--env K=V]... -- CMD [ARGS...]` or
  `dispatch mcp add NAME --url URL [--header K=V]...` (`--disabled`,
  `--config PATH`), written through `toml_edit`.
- **Tests.** `dispatcher-mcp` has a `test-server` feature: an rmcp server
  (`test_server::TestServer`: `echo`, `add`, `fail`, `slow`, `env`,
  `toggle`, `crash`, plus odd names and schemas) and the
  `dispatcher-mcp-test-server` binary serving it on stdio. The crate's
  dev-dependency on itself turns the feature on for tests, so
  `CARGO_BIN_EXE_dispatcher-mcp-test-server` is set; normal builds skip the
  binary. HTTP tests serve the same handler in-process on `127.0.0.1:0`.

## 8c. AI module: prompts, comparison, evals, MCP inspector (M5)

The AI module is for people who build on LLMs: a prompt playground, the same
prompt over several models side by side, every tool call the model makes, evals
that run in CI, and an inspector for MCP servers. Like everything else it is a
set of actions; the CLI and the app are clients of them.

### Where it lives: `dispatcher-ai`

A new crate, `dispatcher-ai`, depends on `core`, `protocol` and `agent`. It
reuses the agent's provider layer instead of growing its own:

- **Why not inside `dispatcher-agent`.** The agent is a tool loop over the
  registry with sessions and approvals; the playground is a one-shot runner over
  user-authored prompt files with recording, comparison and grading. They share
  only the providers and the credential lookup. Keeping them apart keeps the
  agent crate focused and lets the AI module evolve (persistence, datasets) on
  its own.
- **Why not a provider crate of its own.** Moving `provider` and `credentials`
  out of `dispatcher-agent` would churn every agent import and its tests for no
  behavior change. `dispatcher-agent` already depends only on core and protocol,
  so `dispatcher-ai → dispatcher-agent` adds no cycle and no heavy dependency.
- **The refactor in `dispatcher-agent`** is small and keeps agent behavior and
  tests unchanged:
  - `ProviderFactory` (public) builds an `Arc<dyn Provider>` for a
    `ProviderKind` from `AgentConfig` (base URLs, fallbacks, thinking display)
    and the host `SecretStore`, caching one `CredentialResolver` per provider
    so an `ant` token is fetched once. `AgentRuntime` now holds one; its test
    override (`set_provider`) moved into it.
  - `ProviderRequest` gains `max_tokens: Option<u32>` and
    `temperature: Option<f64>`. The agent leaves both `None`, so its requests
    are byte-identical. Anthropic uses `max_tokens` (default 64000) and never
    sends `temperature` (API version `2026-10-21` rejects sampling
    parameters on every model); OpenAI-compatible sends
    `max_completion_tokens` and `temperature`.
  - `Provider::request_body(&ProviderRequest) -> Value` (default `null`),
    implemented by both providers, so a run can record the exact JSON body
    it sent. Bodies hold no credentials (those are headers).
- **Credentials** are exactly the agent's: keychain `dispatcher:providers` /
  `api-key/<provider>`, then `ANTHROPIC_API_KEY` / `OPENAI_API_KEY`, then
  `ant auth`. Defaults (provider, model, effort, base URLs) come from the same
  `agent.toml`. Keys never appear in outputs, records or events.
- **Host.** `HostBuilder::ai(bool)`, default on; `dispatcher_ai::register`
  after the agent, `dispatcher_ai::bind(&registry, spawner)` after `build()`
  (for tools bound to actions, like the agent's `bind`). Tests use
  `register_with(builder, AiOptions { config_path, env, ... })` with
  wiremock as `base_url`.
- **The MCP inspector lives in `dispatcher-mcp`**, next to the client it
  inspects (it needs each server's live rmcp `Peer`). It extends `mcp.servers`
  / `mcp.server_tools` instead of duplicating them.

Dependency direction after M5:

```
host ─> ai ─> agent ─> protocol ─> core
```

### Workspace files

Prompts and evals are plain TOML in the workspace, next to `requests/`:

```
my-api/
  prompts/
    summarize.toml
    support/triage.toml        # id "support/triage", like request ids
  evals/
    triage.toml
```

Ids are paths under `prompts/` (or `evals/`) without `.toml`, with the same
rules as request ids (`RequestId` validation, `slugify` for new names). Files
are read and written through the workspace's `WorkspaceStore` (§10 seam 4),
re-read on every action (no cache to go stale; the files are small), and
saved with `toml_merge::render`, so comments, key order and unknown keys
survive. Every file carries a `Revision` (content hash) for
`expected_revision` checks, as requests do. A file that doesn't parse is a
diagnostic in `prompt.list`/`eval.list` and a `failed` error when used.

#### Prompt file (`prompts/support/triage.toml`)

```toml
name = "Triage a ticket"
description = "Classifies a support ticket"    # optional
# provider = "anthropic"          # anthropic | openai_compat; default: from the model, else agent.toml
model = "claude-sonnet-5-5"       # default: agent.toml's model for the provider
system = '''
You triage support tickets for {{product}}.
'''

[params]                          # all optional
max_tokens = 1024                 # default: provider default (Anthropic 64000)
effort = "low"                    # low | medium | high | xhigh | max (Anthropic; reasoning_effort for OpenAI-compatible)
temperature = 0.2                 # OpenAI-compatible only; never sent to Anthropic
max_turns = 4                     # model calls per run when tools answer (default 4)

[vars]                            # defaults for {{variables}}
product = "Dispatcher"

[[messages]]
role = "user"                     # user | assistant
content = "Ticket: {{ticket}}"

[[tools]]
name = "lookup_order"
description = "Looks up an order by id"
input_schema = '''
{"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}
'''
response = '''{"status": "shipped"}'''   # optional canned result (JSON text)
# action = "request.send"               # or: run a Dispatcher action (approvals apply)
```

- **Interpolation reuses core's.** `system`, every message `content` and each
  tool's `response` are rendered with `interpolate::render_strings`, the same
  parser, strictness and `Scope` as requests: every missing variable is
  reported at once (`invalid_input`, `details.missing`). Precedence, highest
  first: run input `vars`; the prompt's `[vars]`; then, when the run names a
  workspace environment (or the manifest has a default), the usual layers
  (`.dispatcher/local.toml`, environment secrets, environment vars, workspace
  vars). Secret values that went into a prompt are masked as `••••` in the
  recorded run, its events and its outputs (the model still sees them).
- **JSON is stored as text** (`input_schema`, `response`), like JSON bodies.
- **Tools.** A tool with neither `response` nor `action` is *inspect-only*: the
  run records the model's call and stops (`stop_reason: "tool_use"`). When
  every call of a turn can be answered (canned `response` or `action`), the
  results go back and the run continues, up to `max_turns`. `action` tools
  run through the registry as `Caller::Agent { session: "prompt:<run_id>" }`,
  so policy, approvals and audit apply exactly as for the agent. A tool's
  input is validated against its `input_schema` before an action runs.

#### Eval file (`evals/triage.toml`)

```toml
name = "Triage accuracy"
prompt = "support/triage"            # prompt id
models = ["claude-haiku-5-5", "claude-sonnet-5-5"]   # optional; default the prompt's model
concurrency = 4                       # cases in flight (default 4, max 16)
threshold = 1.0                       # pass rate needed for the eval to pass (default 1.0)

[[assert]]                            # applies to every case
type = "not_contains"
value = "I cannot help"

[[cases]]
name = "refund"
vars = { ticket = "I want my money back" }

[[cases.assert]]
type = "contains"                     # contains | not_contains | equals | regex | json_valid | json_schema | tool_called | llm_judge
value = "refund"
# case_sensitive = false              # contains / not_contains / equals; default true

[[cases.assert]]
type = "llm_judge"
rubric = "The answer classifies the ticket as a refund request."
# model = "claude-haiku-5-5"          # default: the eval's judge_model, else the prompt's model
```

Assertions, on the run's final text:
- `contains` / `not_contains` / `equals` (`value`, `case_sensitive`;
  `equals` trims whitespace);
- `regex` (`pattern`, Rust `regex` syntax);
- `json_valid`; `json_schema` (`schema`, JSON text; the text, or the first
  fenced ```json block in it, must validate);
- `tool_called` (`name`, optional `input_contains` JSON object: a subset match);
- `llm_judge` (`rubric`, optional `model`): one extra model call that must
  answer with a first line of `PASS` or `FAIL` and a reason; anything else
  fails the assertion with the judge's text.

A case passes when its run succeeded and every assertion (eval-level then
case-level) passed.

### Runs and results (in memory)

Runs live in an `AiRuns` service, in memory like responses: the last 200
prompt runs and the last 20 eval runs, ids from core's `time_ordered_id`
(ULID-like, sortable, unique across restarts) so they can be persisted later
(`.dispatcher/runs/`, JSONL) without changing ids.

A **run record** keeps everything needed to inspect a call:

```
{ run_id, group?, prompt_id?, workspace_id?, provider, model, model_used?,
  started_ms, latency_ms, ttft_ms?, stop_reason, ok, error?: ActionError,
  usage: { input_tokens, output_tokens, cache_* }, text, thinking[],
  turns: [{ request (the JSON body sent), response (the assistant message as
            returned), stop_reason, usage, latency_ms, ttft_ms? }],
  tool_calls: [{ turn, call_id, name, input, source: "mock"|"action"|"none",
                 output?, is_error, duration_ms? }] }
```

`group` ties the runs of one `prompt.compare` or `eval.run` together.

### Actions

| id | effect | input → output |
|---|---|---|
| `prompt.list` | read | `{workspace?}` → `{prompts: [{id, name, model?, description?}], diagnostics}` |
| `prompt.get` | read | `{workspace?, id}` → `{id, prompt, revision}` |
| `prompt.create` | write | `{workspace?, folder?, name, prompt?}` → `{id, prompt, revision}` (id = folder/slugify(name), `-2`… on collision) |
| `prompt.update` | write | `{workspace?, id, patch, expected_revision?}` → `{id, prompt, revision}`; each field present in `patch` replaces the stored one |
| `prompt.delete` | write | `{workspace?, id, expected_revision?}` → `{id}` |
| `prompt.run` | external, long-running | `{workspace?, id? \| prompt?, vars?, env?, model?, provider?, params?, run_id?}` → run record |
| `prompt.compare` | external, long-running | `{workspace?, id? \| prompt?, models: [2..8], vars?, env?, params?, group_id?}` → `{group_id, runs: [run record]}` |
| `prompt.runs` | read | `{prompt?, group?, limit?}` → `{runs: [run summary]}` newest first |
| `prompt.result` | read | `{run_id}` → run record |
| `eval.list` | read | `{workspace?}` → `{evals: [{id, name, prompt, cases, models}], diagnostics}` |
| `eval.get` | read | `{workspace?, id}` → `{id, eval, revision}` |
| `eval.run` | external, long-running | `{workspace?, id, models?, env?, concurrency?, eval_run_id?}` → eval result |
| `eval.result` | read | `{eval_run_id}` → eval result |
| `mcp.inspect` | read | `{server, wait_ms?}` → server info, protocol version, capabilities, instructions, tools (full schemas and annotations), resources, resource templates, prompts |
| `mcp.call` | external | `{server, tool, arguments?}` → `{request, response, is_error, duration_ms}`: the JSON-RPC `tools/call` request and its raw result |
| `mcp.read_resource` | external | `{server, uri}` → `{request, response, duration_ms}` |
| `mcp.get_prompt` | external | `{server, name, arguments?}` → `{request, response, duration_ms}` |

- **Models.** A model string is `[provider:]model`: `anthropic:` and
  `openai_compat:` (or `openai:`) prefixes pick the provider; otherwise a
  `claude-*` model is Anthropic and anything else uses the prompt's provider,
  else `agent.toml`'s. So `llama3.2:latest` stays a local model.
- **Errors.** A provider failure of `prompt.run` is the agent's
  `provider_error` (`failed`/`transport`, `details.kind`) with
  `details.run_id`; the failed record is still stored. In `prompt.compare`
  and `eval.run` a failed run is a result (`ok: false`, `error`), not an
  action error; only bad input fails the whole action.
- **Parallelism.** `prompt.compare` runs every model at once (`join_all`);
  `eval.run` runs case × model pairs through `buffer_unordered(concurrency)`.
  Both honour the invocation's cancellation.
- **`mcp.*` inspector actions** need MCP clients (the daemon, or a host
  built with `mcp_clients(true)`), and a server that is `ready`
  (`failed` otherwise, with its status). The `request` in their output is the
  JSON-RPC message as Dispatcher built it (`{jsonrpc, method, params}`; rmcp
  assigns the id on the wire) and `response` the raw result object.
  `mcp.call` reaches tools by their server name, so it also works for tools
  Dispatcher couldn't register as actions (a non-object schema).
  Dispatcher's own MCP server treats the actions that reach an external
  server's tools, resources or prompts (`mcp.call`, `mcp.read_resource`,
  `mcp.get_prompt`) like the `mcp.<server>.<tool>` actions: hidden from
  `tools/list` and refused on `tools/call` unless
  `expose_mcp_client_tools(true)` (`client::reaches_client_tools`).
  Approval is not the gate for this. `mcp.inspect`, `mcp.servers`,
  `mcp.server_tools` and `mcp.reload` are offered either way.
  The live rmcp `Peer` is kept in the server's slot while it is `ready`
  (`McpClients::peer`).
- **Approval.** Under `InteractivePolicy`, agents and MCP clients need
  approval for `prompt.run`, `prompt.compare`, `eval.run` (external) and the
  prompt writes; the MCP server offers them like any action.

### Events

New `Event` variants, all carrying `run_id` (and `group` when part of a
compare or eval) so clients can filter: `PromptRunStarted {run_id, group,
prompt_id, provider, model}`, `PromptRunDelta {run_id, text}`,
`PromptRunToolCall {run_id, call_id, name, input}` and `PromptRunFinished
{run_id, group, ok, stop_reason}`; `EvalCaseFinished {eval_run_id, case,
model, passed}`. Inputs carry an optional client-chosen `run_id` / `group_id`
/ `eval_run_id` (`[A-Za-z0-9_-]{1,64}`) so a client can subscribe before the
action answers, like `agent.run`'s session.

### CLI (as built)

```
dispatch prompt list [--json]
dispatch prompt run <ID> [--var k=v]... [--env NAME] [--model M] [--json]   # streams text; stats on stderr
dispatch prompt compare <ID> --model M --model M... [--var k=v]... [--json]
dispatch eval list [--json]
dispatch eval run <ID> [--model M]... [--env NAME] [--concurrency N] [--json]   # exit 1 when the eval fails
dispatch mcp inspect <SERVER> [--call TOOL [--args JSON]] [--wait-ms MS] [--json]
```

Modules: `commands/prompt.rs`, `commands/eval.rs`, `commands/mcp_inspect.rs`
(an `McpCommand::Inspect` variant). All take `--workspace DIR` (else the
workspace around the current directory, opened with `workspace.open` and
passed by root path).

- **Backend.** `prompt` and `eval` use the default selection (daemon if
  running, else embedded; `--daemon`/`--no-daemon` as usual). `mcp inspect`
  uses the daemon if one answers; otherwise it builds an embedded host with
  MCP clients on (`backend::embedded_host_with_mcp_clients`), waits up to
  `--wait-ms` (default 20 s) for the server, and dropping the host on exit
  kills the servers it started.
- **`prompt run`** subscribes to events, then invokes `prompt.run` with a
  client-chosen `run_id` (`cli-<uuid>`). `PromptRunDelta` text for that run
  goes to stdout as it streams (anything a lagged subscriber missed is
  printed from the record); tool calls (`→ name {input}`, then `✓ mock|action
  {output}` or "not answered") and a stats line (`end_turn · model · 812 ms ·
  ttft 240 ms · 30 in / 7 out tokens · run cli-…`) go to stderr. `--json`
  prints only the record.
- **`prompt compare`** prints each model's answer under `── ✓ model ──`,
  then a table (latency, ttft, tokens, stop reason); `--json` prints
  `{group_id, runs}`.
- **`eval run`** prints `✓/✗ case model latency` with the first failed
  assertion (`regex: no match for /^bug/`), and a summary line ending in
  `PASS` or `FAIL`; `EvalCaseFinished` progress goes to stderr while it runs.
- **`mcp inspect`** prints the server line (status, kind, server info,
  protocol), instructions, each tool with its action id and side effect and
  a one-line input schema (`{text: string*}`, `*` required), resources,
  templates and prompts. `--call TOOL --args JSON` prints the JSON-RPC
  request and the raw result instead.
- **Exit codes.** 0 ok. 1: a failed run, a `refusal` or `max_tokens` stop,
  any failed model in a compare, an eval below its threshold, a server that
  isn't connected, a tool result with `isError`. 2: usage and workspace
  errors, unknown prompt/eval/server ids, missing variables (with a `--var`
  hint), bad `--args`, `no_credentials` (with the setup steps).

### App (as built)

- **Playground** (`playground.rs`, with the GPUI-free view model in
  `playground_model.rs`). Toggled with ⌘⇧A, the toolbar's terminal button or
  "Toggle Prompt Playground" in the palette; it takes the place of the
  request editor and response viewer (so the sidebar and agent panel stay
  where they are).
  - Header: a prompt select (`prompt.list`, refreshed on
    `WorkspaceChanged` under `prompts/`), reload, a models input (one model
    to run, several comma-separated to compare; empty uses the prompt's),
    Run, Compare, and Stop while running.
  - Left: editors for the system prompt, the last user message and the
    vars (`NAME=VALUE` lines); earlier messages are shown read-only. A run
    first saves edits with `prompt.update` (`expected_revision`; a
    `conflict` asks to reload), so runs are of the file on disk and keep its
    id in the history.
  - Right: one column per run. `prompt.run` / `prompt.compare` are inline
    invocations with a client-chosen `run_id` / `group_id` and a cancel
    token (Stop). `PromptRunStarted` maps a compare's run ids to columns
    (by model), `PromptRunDelta` streams text (markdown), `PromptRunToolCall`
    lists calls live; the returned record then fills the stop reason, the
    tool calls with input and output, and a stats line (`end_turn · 812 ms ·
    ttft 240 ms · 30 in / 6 out`).
  - Hooks in `app.rs` are small: a field, `PromptRun*`/`WorkspaceChanged`
    forwarding, `set_workspace` on open, the center-panel swap, the toolbar
    button and the action.
- **Deferred** (headless parts are complete and reachable from the palette
  and CLI): an eval results table (`eval.run` / `eval.result`), the MCP
  inspector view (`mcp.inspect` / `mcp.call`), editing tools, params and
  earlier messages in the playground, a run-history browser
  (`prompt.runs`), and showing the raw request/response JSON of each turn.

## 9. Security model (forward-looking)

- **Cookies and tokens are credentials.** They live only in the OS keychain,
  never in workspace files or logs.
- **Browser cookie sync (M3)** is opt-in per domain, with an allowlist stored in
  local config and explicit consent.
- **Every agent and MCP invocation is audited** to an append-only JSONL file:
  timestamp, caller, action, redacted input, outcome. Actions that touch a
  browser session are always audited and always need approval, unless the user
  sets a per-domain policy.
- **Impersonation and in-page modes** are for the user's own apps and authorized
  testing. The README says so, and the modes need explicit per-domain
  enablement.

## 10. Open-core readiness (optional paid layer, Obsidian-style)

The project should be able to add paid offerings later, the way Obsidian does:
the app is free and fully usable, and paid extras are optional. The goal is to
keep that door open without building any of it now.

**The free core stays complete.** Everything local is free and open source
(MIT/Apache-2.0) forever:
- workspaces
- every send mode
- the CLI
- the built-in agent with the user's own API keys
- MCP
- the browser bridge
- containers
- plugins

A paid feature never takes away or cripples a local capability.

**Paid candidates are services or add-ons.** These are things that naturally
cost money to run or serve teams:
- end-to-end encrypted workspace sync
- team sharing and roles
- hosted scheduled runs and monitors
- published API docs
- a hosted agent with bundled model credits
- an SSO and audit-export pack for companies
- a commercial-use license or supporter tier

**The core needs four seams so these can plug in later:**

1. **Modules.** Paid features are ordinary modules: they register actions,
   transports, panels and sync backends through the same API as first-party
   modules. They live in a separate (private) repository and crate, and the open
   build never depends on them.
2. **`Entitlements` trait in core.** It answers `has(feature) -> bool`. The
   open-source host installs `AllFeatures`, which always returns true for
   open-source features and knows no paid ones.
   - A paid module brings its own entitlement source: a license key verified
     offline with an Ed25519 signature, plus an optional online refresh.
   - Core code never branches on license state; only paid modules check it.
3. **Optional accounts.** "No accounts" stays true for the core. An account
   exists only inside the paid modules, and signing in is never needed to use
   the app.
4. **Storage abstraction.** Workspace I/O goes through a `WorkspaceStore` trait
   (filesystem in the core). A sync add-on then wraps it instead of patching
   file access.

**Legal and branding notes** (decisions for the maintainer, not code):
- Permissive licensing lets anyone fork the core, which fits open core. The
  "Dispatcher" name and logo should be protected as a trademark so forks can't
  pass themselves off as the official product.
- Contributions under MIT/Apache can be used in proprietary add-ons without a
  CLA. Add a DCO sign-off for provenance.

## 11. Testing and CI

- **Core:**
  - Unit tests for parsing, round-trip saving (comments preserved), the
    interpolation edge cases, registry validation, policy and errors.
  - Golden fixture workspace under `tests/fixtures/`.
- **HTTP:** integration tests against `wiremock` 0.6, covering methods, query,
  headers, JSON/text/form bodies, redirects, timeouts and timing presence.
- **CLI:** `assert_cmd` tests against a fixture workspace and wiremock, checking
  exit codes and JSON output.
- **App:** `#[gpui::test]` for view-model logic such as palette filtering and
  editor-to-patch conversion. No pixel tests in M1.
- **CI (GitHub Actions):** a matrix of `ubuntu-latest` and `macos-latest`
  running fmt, clippy and tests. It uses `Swatinem/rust-cache`, and on Linux
  installs the GPUI system packages.
  - fmt: `cargo fmt --check`
  - clippy: `cargo clippy --workspace --all-targets -- -D warnings`
  - tests: `cargo test --workspace`
