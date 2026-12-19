# Dispatcher architecture

This document records the design decisions and the reasons behind them. When a
decision changes, update it here in the same change.

Research baseline: December 2026, with these versions:
- `gpui` 0.3.0
- `gpui-component` (git main at `c4e62e5`, pre-0.14)
- `reqwest` 0.13
- `wreq` 0.16.5 / `wreq-util` 0.2.1
- `rmcp` 3.13
- `wasmtime` 51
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
   function. WASM plugins (M5) will register through the same interfaces.

## 2. Crates

The brief named the crates `dispatch-*`. On crates.io, `dispatch` and
`dispatch-core` are taken by unrelated projects, so the crates are named
`dispatcher-*` and stay publishable. The binary is still called `dispatch`.

```
crates/
  windlass-core/        the Windlass kernel (§15): action registry, approvals broker, audit (and the JSONL file sink with rotation), jobs, event bus, secret stores (memory, chain, the product's env variables), comment-preserving TOML writes. Product-neutral; depends on no workspace crate.
  windlass-keychain/    the OS keychain as a secret store (§5, Secrets): keyring-core and the per-OS stores, service prefix from the product. Depends only on windlass-core.
  windlass-cli/         CLI conventions (§8, §8b, §15 "App runtime"): coding-agent detection, exit codes and `run_main`, user-only refusals, daemon wiring (spawn, connect, build checks, backend choice, client roots), `daemon start|stop|status` and a standard `daemon run`, the approvals console, harness detection and MCP client configs. Plain functions; opt-in features `mcp` (the stdio proxy, MCP over HTTP in `daemon run`) and `clap` (the standard subcommands as clap types). Depends on windlass-core, windlass-protocol and windlass-daemon (and windlass-mcp with `mcp`).
  windlass-ui/          the Windlass app shell (§7, §15): the gpui-component wrapper (`ui/`), command palette, approval cards, status-bar pieces. Product-neutral; depends on windlass-core only.
  dispatcher-core/      model, workspace I/O, interpolation, Dispatcher's product on the kernel (re-exported at the old paths), policy rules, events, cURL/HAR/.http conversion. No UI, no HTTP client.
  dispatcher-http/      transports (Direct on reqwest; Impersonated on wreq behind the `impersonate` feature), installed into core's Transports service
  dispatcher-host/      composition root: builds a Host = core + all first-party modules + a tokio runtime
  windlass-protocol/    the Windlass daemon protocol (§2b): wire types (JSON-RPC over a Unix socket), the `Backend` trait over a product's event type, server loop, client, `AppIdentity`, build identity and upgrades. Depends only on windlass-core.
  windlass-daemon/      the Windlass daemon lifecycle (§2b): single-instance lock, socket lifecycle, idle exit, job cleanup, executable watch, signals, logging, around a product's `DaemonApp` (or the ready `RegistryApp`). Depends on windlass-core + windlass-protocol (and windlass-mcp with `mcp-http`).
  windlass-mcp/         the Windlass MCP layer (§8b): rmcp server (any Backend's actions as MCP tools; stdio helper, the HTTP router) and MCP client (external servers' tools as mcp.<server>.<tool> runtime actions), configured by an `McpProduct`. Depends on windlass-core + windlass-protocol.
  dispatcher-protocol/  Dispatcher's identity (`DISPATCHER`) on windlass-protocol; re-exports the rest at the old paths, with `Backend`, `Client`, `EventStream`, `RegistryBackend` and `Checked` fixed to Dispatcher's `Event`. Depends on core + windlass-protocol.
  dispatcher-daemon/    the Dispatcher daemon on windlass-daemon: its `DaemonConfig`, the `.dispatcher/` file watcher, browser bridge, MCP clients' shutdown and MCP HTTP wiring, `daemon_host_builder`. Built on host.
  dispatcher-mcp/       Dispatcher's MCP preset on windlass-mcp (`dispatcher::product()`, tool groups, `mcp.toml`'s location, `HTTP_ADDR`) and aliases fixing the server types to Dispatcher's `Event`; holds Dispatcher's MCP tests (tool list snapshot, server, reconnect).
  dispatcher-agent/     M2: LLM providers, tool loop over the registry (`agent.*`). Depends on core + protocol.
  dispatcher-browser/   M3: browser bridge (bridge socket, native-messaging host, install), `browser.*` actions, in-page transport, core's BrowserSession service (per-domain consent, synced cookies; M4), CDP sessions for agent browsing (M4). Depends on core only.
  dispatcher-cli/       `dispatch` binary (clap). Thin client over Host.
  dispatcher-app/       GPUI desktop app on windlass-ui. Thin client over Host.
  quarry-core/          spike (docs/plans/windlass.md): Quarry, a database client (SQLite, Postgres via sqlx) as actions on the windlass-core registry, with its own `Product`, policy and audit. Depends only on windlass-core. Not released.
  quarry-daemon/        spike: Quarry's AppIdentity (`QUARRY`, socket quarry.sock), its daemon's registry (interactive approvals) and its McpProducts. Not released.
  quarry-cli/           spike (docs/plans/windlass.md): the `quarry` binary: its domain commands plus windlass-cli's standard ones (`daemon`, `approvals`, `mcp`, `actions`, `call`, `setup`, `completions`). Not released.
  # later
  dispatcher-plugin-api M5: WIT + wasmtime host
extension/              M3: Chrome MV3 extension (TypeScript; §8c)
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
     │        ├─> agent, mcp (client), browser ─> core
     │        └─> windlass-keychain ─> windlass-core
cli ───> windlass-cli ─> windlass-daemon, windlass-protocol, windlass-core
cli ───> daemon ─> host, protocol, mcp, browser, windlass-daemon
cli ───> mcp ─> protocol, core, windlass-mcp
cli ───> browser ─> core
cli, app ─> protocol ─> core, windlass-protocol
app ─> windlass-ui ─> windlass-core
core ─> windlass-core

windlass-daemon ─> windlass-protocol, windlass-core (+ windlass-mcp: feature mcp-http)
windlass-mcp ───> windlass-protocol, windlass-core
windlass-cli ───> windlass-daemon, windlass-protocol, windlass-core (+ windlass-mcp: features mcp, clap)
windlass-keychain ─> windlass-core
windlass-protocol ─> windlass-core
```

- `windlass-core` depends on no other workspace crate, has no UI or network
  client, uses only `tokio::sync`, and names no product (no HTTP, requests,
  hosts, URLs, browser, Dispatcher). What differs per app comes in through
  its `Product` trait: the event type, approval texts, caller labels and
  input redaction. Dispatcher is `dispatcher_core::action::Dispatcher`;
  `Registry`, `RegistryBuilder`, `ApprovalBroker` and `EventBus` in
  `dispatcher-core` are aliases of the kernel's types for it.
- `windlass-protocol`, `windlass-daemon`, `windlass-mcp`, `windlass-keychain`
  and `windlass-cli` depend only on other `windlass-*` crates and external
  crates, and name no product either. `windlass-keychain` is its own crate
  so `windlass-core` stays free of OS-specific dependencies.
  What differs per app comes in through an `AppIdentity` (names, paths, env
  prefix, version, release flag), the event type (`Backend::Event`, any
  `WireEvent`), a `DaemonApp` and an `McpProduct`. The `dispatcher-*` crate
  of each keeps Dispatcher's values and re-exports the rest, so old paths
  keep compiling; Dispatcher's own code imports generic items from the
  `windlass-*` crates directly.
- `core` depends only on `windlass-core`. It re-exports the kernel's modules
  at their old paths (`dispatcher_core::action`, `::secrets`, `::events`,
  `::toml_merge`, `::entitlements`), adding Dispatcher's pieces: the flat
  `Event` enum (kernel variants plus Dispatcher's, same JSON), the
  `InteractivePolicy`, the approval texts, `RequestTarget` as the approval
  target (`"request"` key), `redact_action_input` with cURL/HAR/.http, the
  `DISPATCHER_SECRET_*` env store (an alias of the kernel's
  `EnvSecretStore<Dispatcher>`) and keychain naming, and extension traits
  (`ActionContextExt::events`, `ApprovalPolicyExt::policy_service`,
  `SecretKeyExt::service`, `CallerSecretEnvExt`, `TargetCheckExt::request`).
- `windlass-ui` depends on `windlass-core`, gpui and gpui-component (the
  app's exact pins), never on a `dispatcher-*` crate, and names no product.
  It reaches the backend only through its `ActionClient` trait (the app's
  `Api` implements it), so it needs neither `host` nor `protocol`.
- `http` depends only on `core`.
- `app` must not reach past `host` into module internals for behavior. It may
  use `core` model types for rendering.

## 2b. Process model: one daemon, many clients

Dispatcher runs as a long-lived per-user **daemon** (`dispatch daemon run`;
a separate `dispatcherd` binary may come later). It owns:
- the open workspaces
- the action registry
- the response store
- background jobs (monitors, long streams, agent runs)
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
  - `dispatch daemon start|stop|restart|status` manage it, and so does the
    app's Settings window (§7), through the same commands.
- **Embedded mode.** CI and one-shot scripts shouldn't need a daemon.
  - `Host` is an ordinary library type. `dispatch --no-daemon` runs everything
    in-process. That is also the default when `CI` is set or no daemon is
    running: without `--daemon`, the CLI uses a daemon only if one already
    answers, and never starts one (§8).
  - Clients program against one `Backend` trait with two implementations,
    `InProcess(Host)` and `Remote(Client)`. Behavior is identical either way,
    because both go through `Registry::invoke`.
- **Protocol** (`windlass-protocol` crate; Dispatcher's identity in
  `dispatcher-protocol`):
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
- `windlass-protocol`: wire types, the `Backend` trait, server loop, a client
  with an auto-spawn helper, build identity and upgrades.
  `dispatcher-protocol` adds Dispatcher's identity.
- `windlass-daemon`: lock, socket lifecycle, idle exit, job cleanup and
  upgrades around a `DaemonApp`. `dispatcher-daemon` is Dispatcher's app on
  it (file watching, browser bridge, MCP wiring), built on
  `dispatcher-host`.

The CLI and the app depend on `protocol` (remote) and `host` (embedded).
The CLI also depends on `daemon`, because the daemon process is
`dispatch daemon run`.

### Product identity (`AppIdentity`)

The protocol and the daemon name no product themselves. Every
product-specific value comes from one `windlass_protocol::AppIdentity`
(`const`-constructible; §15): `name` (the server name in the handshake and
`daemon.status`, and the `<name>-daemon` runtime threads), `display_name`,
`config_dir` (the per-user socket directory name), `env_prefix`
(`<PREFIX>_SOCKET`, `<PREFIX>_TEST_BUILD_ID`, `<PREFIX>_TEST_VERSION`),
`keychain_service`, `socket_file` (`daemon.sock`; the lock, log and token
files are named after the socket), `mcp_server_name`, `version` and
`release_build`. The MCP layer reads it too: `serverInfo`/`clientInfo`
(`mcp_server_name`, `version`, `display_name` as the title), `mcp.toml`'s
location (`$<PREFIX>_MCP_CONFIG`, else `<config dir>/<config_dir>/mcp.toml`)
and where `{{secret:NAME}}` in it lives (`<keychain_service>:mcp`,
`<PREFIX>_SECRET_<NAME>`). The kernel's batteries read it as well:
`state_dir()` (the OS state directory, else the local data directory, plus
`config_dir`) and `audit_path()` (`<state dir>/audit.jsonl`) for the file
audit, `keychain_service` for `windlass-keychain`, and `caller_env()`
(`<PREFIX>_CALLER`) for `windlass-cli`'s agent detection.

Dispatcher's is `dispatcher_protocol::DISPATCHER` (`dispatcher`,
`Dispatcher`, `DISPATCHER`, `daemon.sock`, the workspace version), so every
path and variable below is the same as before identities. The one module
that defines it also keeps the API from before identities working for
Dispatcher callers: `default_socket_path()`, `SOCKET_PATH_ENV`,
`build_info::TEST_BUILD_ID_ENV`/`TEST_VERSION_ENV`, `serve(...)` and
`DaemonConfig::new`/`from_env`. Everyone else uses
`AppIdentity::default_socket_path`, `BuildInfo::current_for(&DISPATCHER)`,
`ServerConfig::new(&DISPATCHER)` and `DaemonConfig::for_identity`/`from_env_for`
(`BuildInfo::current()` and `ServerConfig::default()` went with the move to
`windlass-protocol`: inherent and trait impls can't live in the product's
crate). `crates/dispatcher-daemon/tests/identity.rs` pins Dispatcher's
socket, lock, log, token and bridge paths and its variable names;
`dispatcher-protocol`'s unit tests pin its computed socket paths.

The release flag is the product's: `DISPATCHER` is built with
`.with_release_build_env(option_env!("DISPATCHER_RELEASE_BUILD"))`, so the
variable the release workflow sets is read when `dispatcher-protocol`
compiles (cargo tracks `option_env!`, so changing it rebuilds the crate).
`windlass-protocol`'s `build.rs` only records the commit and the dirty flag.

### Daemon lifecycle (as built, M1)

`dispatcher_daemon::run(DaemonConfig, Host)` (or `run_blocking(config)`,
which builds a multi-threaded runtime and a default `Host` on it with
`HostBuilder::with_handle`). The steps are `windlass_daemon::run(config,
app)`'s; Dispatcher's `DaemonApp` adds what is marked (app) below: it binds
the MCP HTTP endpoint and serves the browser bridge in `start`, spawns the
file watcher and the MCP HTTP server in `spawn_tasks`, reports browser work
as `busy`, is `pinned` while serving MCP over HTTP, and closes the MCP
clients, the bridge and its browsers in `stop`:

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
       request's revision (`RequestChanged`), or the environment, manifest
       or folder.toml value (`WorkspaceChanged { workspace_id, path }`).
       The daemon's own saves already updated memory and emitted their
       event, so the watcher stays silent for them: no duplicates.
     - Not covered: `.dispatcher/local.toml` (per-user, ignored on
       purpose).
   - **Job GC.** Finished jobs are forgotten `job_retention` (default 1 h)
     after they finish (`JobManager::remove_finished_before`).
   - **Idle timer.** With no connected clients and no queued or running
     jobs for `idle_timeout` (default 30 min, `None` = never), the daemon
     exits.
   - **Executable watch** (replaceable daemons only, see "Upgrades"). Every
     `exe_poll` (2 s) the daemon fingerprints its executable. Once that
     changed (replaced or deleted by an upgrade) and the daemon is idle (no
     pinning clients, see "Reconnecting clients"; no live jobs, no pending
     approvals), it exits, so the next
     client starts the new binary. This covers `brew upgrade` while nothing
     talks to the daemon.
   - **Signals.** SIGINT and SIGTERM exit cleanly; SIGHUP is ignored so a
     daemon started from a terminal survives it closing.
6. **Exit** (signal, `daemon.shutdown`, `daemon.shutdown_if_idle`, idle,
   executable changed): the server stops accepting and cancels in-flight
   non-detached requests, and the socket file is removed at once (the lock
   is still held, so no other daemon can have bound it). Then running jobs
   are cancelled (logged at info, 2 s grace), MCP servers and browsers are
   stopped, and only then is the lock released. `dispatch daemon stop` waits
   for both the socket and the lock (`dispatcher_daemon::lock_holder`).

**Spawning.** `dispatch daemon start` (and any command that auto-starts the
daemon, through `dispatcher_cli::daemon_spawn::connect_or_start`) runs
`<current exe> daemon run --detached --socket <path>` (the current exe
through `stable_exe::stabilize`, so a Homebrew install starts
`<prefix>/bin/dispatch`, not a Cellar path) in its own process
group (`process_group(0)`; `setsid` would need `unsafe` in `pre_exec`), with
stdin/stdout on `/dev/null` and stderr appended to the log file. It then
waits up to 5 s via `connect_or_spawn`. A reaper thread waits on the child
so a long-lived parent (the app) never keeps a zombie.

A starting daemon whose lock is held fails with `AlreadyRunning` at once if
a daemon answers on the socket. If nothing does (the file is absent, or
there with connections refused: an exiting daemon stops listening a moment
before it removes its socket, and `replace_if_outdated` takes a refused
connection as released), the holder is winding down (or still starting), so
it retries for up to 10 s, logging `waiting for the previous daemon to exit`
once: a replacement started right after `daemon.shutdown_if_idle` waits for
the old daemon instead of failing. Tests hold a daemon in that state with the
debug-only `DISPATCHER_TEST_EXIT_GATE=<file>` (`DaemonConfig::exit_gate`): it
keeps its lock after winding down while the file exists, so a test can watch
the replacement wait and then let go, with no fixed delays.

### Upgrades: replacing a daemon of another build

After an upgrade (brew, the install script, a new app, `cargo install`), a
daemon started by the old binary keeps running, and new clients would talk to
it. The version alone can't tell: two builds of `0.1.0` both say `0.1.0`, and
`PROTOCOL_VERSION` doesn't move for additive changes.

**Build identity** (`windlass_protocol::build_info`). `windlass-protocol`'s
`build.rs` records the git commit (12 hex digits) and a dirty flag; it reruns
when `HEAD`, the reflog or the branch ref moves, not on every edit. The build
id is:
- `<commit>` for a release build: the identity's `release_build` (the
  release workflow sets `DISPATCHER_RELEASE_BUILD=1`, which `DISPATCHER`
  reads at compile time), and the tree is clean;
- `<commit>-dirty-<fp>` or `<commit>-dev-<fp>` for every other build from a
  checkout (two local builds of one commit can't be told apart by the commit,
  and the dirty flag can be stale: say a clean build, an edit, then
  `cargo install --path`);
- `exe-<fp>` without git (a source tarball). The commit is used only if
  `build.rs` itself is tracked by the repository git finds, so a tarball
  unpacked inside an unrelated repository doesn't take that one's `HEAD`.

`<fp>` is an FNV-1a hash of the executable's size and mtime, computed at run
time, so processes started from one file agree and a replaced file differs.
Debug builds only honour `DISPATCHER_TEST_BUILD_ID` and
`DISPATCHER_TEST_VERSION` (the identity's `<PREFIX>_TEST_BUILD_ID` and
`<PREFIX>_TEST_VERSION`; tests run two fake builds from one binary);
release builds ignore them.

The handshake's `server` gains optional `build_id` and `exe` (the daemon's
executable as it started). Old clients ignore them; a new client treats a
daemon without them as an unknown older build.

**Older or newer** (`build_info::freshness`, client side):
1. Same build id: current.
2. The client's own binary was replaced since it started
   (`BuildInfo::is_stale`; `BuildInfo::current` is fixed on first use): the
   client is the old build, so **unordered**, never replaced. This keeps a
   long-running `dispatch mcp` proxy from an upgraded install from replacing
   the new daemon with itself.
3. Different versions (semver): the lower one is older.
4. Same version, different or missing build id: the daemon is **outdated**
   if it reports no executable (it predates build ids), if its executable no
   longer exists, if it is the same file as the client's (compared after
   resolving links, so it was replaced since the daemon started; this is the
   Homebrew `bin/dispatch` link after `brew upgrade`), or if its mtime is
   older than the client's executable. Otherwise **unordered** (for example
   a second install whose binary is newer than ours).

Only an outdated daemon is ever replaced; a newer or unordered one is kept
with a one-line warning (for a newer one, also the first `dispatch` on
`PATH`).

**Idle check.** `daemon.shutdown_if_idle` is answered by the server in one
step: it exits (after replying `{ shutdown: true }`) only if no other
connection pins it (below), no job is queued or running, and the owner's
`BusyProbe` reports nothing. The daemon's probe (`busy_reasons`, the same
definition the executable watch uses) adds pending approvals, a busy browser
bridge (capture, CDP browsers), an MCP HTTP endpoint, and "started by hand":
only a **replaceable** daemon (`dispatch daemon run --detached` without
`--idle-timeout` or `--mcp-http`, i.e. one started on demand with default
settings) may be replaced, since its replacement has the same settings.

No work starts between that decision and the shutdown: the server sets a
draining flag (`ServerStats::set_draining`) *before* checking, and while it
is set `actions.invoke` fails at once with a `transport` error ("the daemon
is shutting down to restart; retry"). It is cleared if the daemon turned out
busy. The executable watch does the same.

**Reconnecting clients.** A client may declare `client.reconnects: true` in
`initialize` (optional, default false; older daemons ignore it). It promises
to reconnect and resubscribe by itself when its connection drops, and to
retry only calls that never ran. Such a connection **pins** the daemon (counts
as another client for `shutdown_if_idle` and the executable watch) only while
it has a request in flight; its event subscription doesn't count. Every other
connection always pins it (`ServerStats::pinning_clients`; `clients` still
counts all, and the idle timer still waits for every connection to close).

`dispatch mcp` proxies declare it, so an MCP client such as Claude Code that
keeps a proxy open no longer blocks an upgrade. `McpServer`
(`windlass-mcp`) retries a call once on a new connection when it failed
with `windlass_protocol::is_retryable`. That holds when the error's
`details.daemon` is `unreachable` (the protocol client never sent it:
`ClientError::Closed` or `Connect`) or `restarting` (refused while
draining; retried after 300 ms). A connection lost after sending
(`ClientError::Lost`) is not retried, since the call may have run. The
proxy's list-changed watcher ends with its connection and is not reopened
eagerly (that would restart a daemon that exited while idle). The next
request reopens it and sends `notifications/tools/list_changed`, since the
new daemon may offer other tools. A proxy whose daemon is still winding
down waits up to the restart budget (15 s) for the new one.

A daemon without the method (`-32601`, i.e. 0.1.0) gets `daemon.status` and
`jobs.list`, then `daemon.shutdown` if the caller is its only client and no
job is queued or running. Such a daemon can't report pending approvals or
whether it was started by hand, so a 0.1.0 daemon started in the foreground
or with `--idle-timeout`/`--mcp-http` is replaced by a default one too. That
is a one-time cost of leaving 0.1.0, accepted because the common case (a
detached 0.1.0 daemon from an earlier install) is exactly what this fixes.

**Replacing** (`windlass_protocol::replace_if_outdated`, shared by the CLI
and the app). After the handshake: compare; if outdated, `shutdown_if_idle`;
if it exits, wait until its socket file is gone (or nothing listens), start
the client's own build through the caller's spawn function, reconnect and
initialize. The new daemon waits for the old one's lock (above). Each wait is
bounded (15 s in the CLI, 6 s in the app); the reconnect returns as soon as
the new daemon answers.

**CLI** (`backend::open_backend*`, `daemon_spawn::check_build`):
- Restarted: one stderr line, `restarted the daemon (was 0.1.0+abc, now
  0.1.0+def)`.
- Outdated and busy: in Auto mode the command runs in-process (as with
  `--no-daemon`) with one `notice:` line saying how to restart it. Commands
  whose state lives in the daemon (`jobs`, `browser`, `mcp servers|reload`,
  through `commands::open_daemon_state`) and Daemon mode (`--daemon`,
  `agent`, browser sessions, `dispatch mcp`) keep it, with a warning.
- `approvals` never replaces the daemon (the approvals live there); it warns
  on a mismatch. `daemon status` shows `build`, `exe` and a `mismatch` line;
  `--json` adds `cli: { version, build_id, exe, freshness }`.
- `$CI`, `--no-daemon` and `--socket` behave as before: no daemon is
  checked when none is used.

**App** (`api::connect_daemon`): the same check, with `dispatch daemon
start` from its bundled `dispatch` as the spawn and that binary's own
identity as the local build (`dispatch build-id`, hidden, prints it as
JSON). So the build compared is the build started, and a restart can't
loop. A `dispatch` too old to answer means no check. If the daemon is busy (or newer), the window shows a notification
("Restart the daemon to finish updating ...") once it opens.

**Logging.** `tracing` to stderr in the foreground. Detached, to the socket
path with a `.log` extension (`daemon.log`), truncated once it passes
10 MiB. `RUST_LOG` overrides `-v`.

### Wire protocol

`windlass-protocol` depends only on `windlass-core`. The `Backend` trait
carries the product's event type (`type Event: WireEvent`); the server
forwards events as their JSON, and kernel code that needs the kernel's own
events among them (the MCP server) reads them with `kernel_event`, since a
product's event type repeats the kernel's variants with the same wire
format.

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
- **Caller secret env.** `actions.invoke` takes an optional `secret_env`
  (`{ "DISPATCHER_SECRET_<NAME>": value }`, `CallerSecretEnv`): the
  client's own secret variables, which replace the daemon's environment for
  that call (§5, "Secret environment variables"). It is additive: older
  clients omit it and get the daemon's environment, older daemons ignore
  it. It is never logged or audited (`Debug` lists names only); only the
  CLI sends it.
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
- **Socket path** (`AppIdentity::default_socket_path`; Dispatcher's values
  shown).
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
| `initialize` | `{ protocol_version, client: { name, kind: ui\|cli\|mcp\|agent\|other, version, reconnects? } }` | `{ protocol_version, server: { name, version, pid, build_id?, exe? }, capabilities: { events, detach, cancel_request, max_message_bytes }, caller }` |
| `actions.list` | none | `[ActionSpec]` |
| `actions.invoke` | `{ action, input?, detach?, secret_env? }` | the output (or a `-32000` error); `{ job_id }` if `detach` |
| `jobs.list` | none | `[Job]` |
| `jobs.get` | `{ job_id }` | `Job` or `null` |
| `jobs.cancel` | `{ job_id }` | `{ cancelled }` |
| `events.subscribe` | `{ types?: [event type] }` (a repeat replaces the filter) | `{}` |
| `events.unsubscribe` | none | `{}` |
| `daemon.status` | none | `{ server, uptime_ms, clients, open_workspaces, jobs_running }` |
| `daemon.shutdown` | none | `{}`, after which the server stops |
| `daemon.shutdown_if_idle` | none | `{ shutdown, busy: [reason] }`; stops after replying only when nothing else uses it ("Upgrades") |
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
pub enum SideEffect { Read, Write, External }   // External = leaves the machine (network, browser); ordered weakest → strongest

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
- **One dispatch pipeline.** `Registry::invoke(Invocation { id, action, input, caller })`
  runs these steps:
  1. Look up the action.
  2. Validate the input against its schema with `jsonschema` (no default
     features).
  3. **Resolve the target, then ask the approval policy** (W2-B).
     - If the action has a `TargetResolver` (registered per action with
       `RegistryBuilder::resolver`, or brought by the policy through
       `ApprovalPolicy::resolvers`), the registry runs it, async and raced
       against cancellation. It gets a `ResolveContext`: the caller, the
       spec, the invocation id and the registry's services, never the
       secret store. It returns a `TargetCheck` (`NotApplicable`,
       `Unresolved`, `Resolved(ApprovalTarget)`) or an error that fails
       the call.
     - **Effective side effect.** A resolved target may report what this
       one call does (`ApprovalTarget::with_effect`): a write run by an
       action declared `Read`. The policy gets a spec carrying the stronger
       of the two (`Read` < `Write` < `External`), and the audit record's
       `effect` says which applied. The declared spec (MCP annotations,
       the palette) is unchanged.
     - The policy decides with `ApprovalPolicy::decide(caller, spec, input,
       target)` and returns the target the handler gets
       (`ActionContext::policy_check`). `Caller` is `Ui{client}`,
       `Cli{client}`, `Agent{session}`, `Mcp{client}` or
       `AgentCli{harness}`. Every variant names its client, because one
       long-lived daemon serves many app windows, CLI processes and MCP
       clients. The decision is `Allow`, `Deny(reason)` or an ask: one
       `Ask { prompt, scope, context }` (`Decision::AskWith`, built with
       `Decision::ask`, `Ask::scoped`, `.with_context`; the older
       `Decision::Ask(prompt)` and `AskScoped` shorthands become the same
       `Ask`). On an ask, the registry waits on the `ApprovalBroker` service
       (`ApprovalBroker::ask_for`) if one is installed (§8b); without one,
       it becomes an `approval_required` error.
     - Policies written before resolvers implement `check_with_target`
       (resolve and decide synchronously); the default `decide` calls it
       when no resolver ran.
     - The core's `DefaultPolicy` allows `Ui` and `Cli` and denies everything
       else. The host installs `InteractivePolicy` instead (§8b).
  4. Run the handler.
  5. Emit `Event::ActionCompleted` / `ActionFailed`.
  6. Append to the **audit sink** (a trait; a no-op by default, the daemon's
     JSONL file in §8b). Every invocation is recorded, including failures at
     any step. The input is recorded unredacted, so a sink that persists
     records must mask sensitive fields itself (`action::redact`).

  **Invocation ids.** `Invocation::new` gives every call an `InvocationId`
  (64 bits, time-ordered, 16 hex digits as a JSON string;
  `Invocation::with_id` to choose one). The handler reads it from
  `cx.invocation_id()`, and it rides in the pending approval, the
  `ActionCompleted`, `ActionFailed`, `ApprovalRequested` and
  `ApprovalResolved` events and the audit record, all as an optional
  `invocation_id` field (left out when absent, so older JSON reads the
  same). The daemon makes its own for calls arriving over the socket (the
  wire protocol doesn't carry the client's).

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
| `workspace.open`  | read     | `{ path }`                                    | `{ workspace: { id, name, root, default_environment, environments: [{key, name, vars?, secrets?}], vars?, diagnostics }, tree, order? }` (variable and secret names only, never values; `order`: requests/folder.toml) |
| `workspace.list`  | read     | `{}`                                          | `{ workspaces: [{ id, name, root, request_count }] }` |
| `workspace.create` | write  | `{ path, name?, vars?, environments?: {key: Environment}, default_environment? }` | same as `workspace.open` |
| `request.get`     | read     | `{ workspace?, id }`                          | `{ request, revision }`     |
| `request.create`  | write    | `{ workspace?, folder?, name, method?, url? }` | `{ id, request, revision }` |
| `request.update`  | write    | `{ workspace?, id, patch: RequestPatch, expected_revision? }` | `{ request, revision }` |
| `request.delete`  | write    | `{ workspace?, id, expected_revision? }`      | `{ id }`                    |
| `request.send`    | external, long-running | `{ workspace?, id? \| request?: InlineRequest, env?, vars?: {name: value}, overrides?: RequestPatch, max_body_bytes?, run? }` | `{ response_id, status, http_version, url, timing, body_size, redirects, duration_ms, headers?, body?, body_truncated?, secrets_masked, assertions?: { passed, failed, results }, captures?: [{ name, secret?, value? }] }` |
| `capture.list`    | read     | `{ run }`                                     | `{ captures: [{ name, secret?, value? }] }` (no value for secrets) |
| `capture.clear`   | read     | `{ run }`                                     | `{ cleared }` (`read`: it only forgets in-memory values, so an agent's `dispatch run` never waits on it) |
| `transport.list`  | read     | `{}`                                          | `{ transports: [{ mode, default_profile?, profiles?: [{ name, alias_of? }] }] }` (M4) |
| `response.get`    | read     | `{ response_id? , workspace?, request_id? , body?: "none" \| "text" \| "base64", max_bytes?, offset?, reveal_secrets? }` | response metadata + `body`, `body_encoding`, `body_size`, `body_truncated`, `secrets_masked` |

- **Many workspaces.** The `Workspaces` service holds every open workspace,
  keyed by canonical root, each behind a `std::sync::RwLock` (no extra
  dependency; its `!Send` guards can't be held across an `.await`). Actions
  take `workspace: Option<String>`, an id (the manifest `id`) or a path. When
  it's omitted and exactly one workspace is open, that one is used; otherwise
  the error is `invalid_input` and lists the open workspaces.
- **`workspace.create`** (added with the demo workspace, issue #32) writes
  `Workspace::create`: a manifest with a new id, the environments (a `dev`
  one when none are given), `requests/` and a `.gitignore`, then opens it.
  `path` must be absolute; an existing `dispatcher.toml` is `conflict`. Bad
  environment keys or a `default_environment` that isn't one of them are
  `invalid_input` before anything is written. `dispatch init` uses it, so
  creating a workspace goes through the registry like every other write
  (agents and MCP clients get an approval prompt: it is `write`).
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
  `method`, `url`, `mode`, `cookies` and `body` replace; `profile` replaces
  (`null` resets it); `settings` merges field by field (`null` resets one); `headers` and `query` take ops applied in order:
  `{op:"set", name, value, enabled?}` replaces every entry with that name in
  place of the first (headers match case-insensitively) or appends,
  `{op:"remove", name}` and `{op:"replace_all", items}`.
- **`request.send` lives in core,** not in `dispatcher-http`. It needs
  interpolation, secrets, workspaces and the response store, which are all
  core. The HTTP crate only provides `Transport` implementations and installs
  them into the `Transports` service (`builder.get_service::<Transports>()`).
- **`request.send` with overrides** sends a modified request without saving it,
  which agents need.
- **`request.send` with an inline `request`** sends a request that was never
  saved (`dispatch get URL`, an agent poking a new endpoint). Exactly one of
  `id` and `request` is given (`invalid_input` otherwise).
  - `InlineRequest` is the request-file shape with `name` and `method`
    optional (GET); a unit test round-trips a full `Request` through it, so
    a new request field can't be forgotten.
  - With `workspace`, the workspace's manifest, environment and local files
    are re-read and its variables, environments and secrets apply, as for a
    saved request. Without it, the request is sent outside any workspace:
    only `vars` interpolate, `env` is `invalid_input`, and the response is
    stored with an empty `workspace_id` and no `request_id` (fetch it by
    `response_id`). Omitting `workspace` never picks the single open
    workspace implicitly: the CLI always says which one it means.
  - No `ResponseReceived` is emitted for inline sends (the event names a
    request, and the UI shows responses next to their request).
  - Why not a separate `request.send_inline` action: one action keeps one
    policy entry and one approval surface. Agents' and MCP clients'
    `request.send` calls are `external`, so inline sends are asked like
    saved ones, and a session grant (scoped to a host, environment and
    method class, §8b "Policy file") covers both; an inline URL's host is
    the caller's, so environment `allow` rules don't vouch for it. Inline headers are masked in approvals and audit by
    the usual name rules (`Authorization`, `Cookie`, ...).
  - Saving is separate: `dispatch get URL --save ID` calls `request.create`
    then `request.update` with the headers, query and body.
- **`request.send` steps.** Re-read the request file under the lock, apply
  `overrides` to the copy, build the `Scope` (`env`, `vars`, secrets) and
  release the lock; `prepare` (secrets are looked up here, outside the lock),
  pick the transport by mode; for `impersonated`, check the URL host's
  per-domain enablement and for `cookies = "browser"`, add the synced
  cookies (both through the `BrowserSession` service, §6); send with the
  invocation's cancel token
  (progress `sending`, `receiving`), store the response and emit
  `ResponseReceived`. Output `url` is the final URL with secrets masked
  (`PreparedRequest::redact`); the stored response's URLs and redirect hops
  are masked the same way, and its headers and text body are masked with
  the send's `SecretMasker` before it is stored (§5, "Secret masking"), so
  `response.get` can't leak them. Environment
  files are re-read before a send too (the manifest, the selected
  environment and the local config), emitting `WorkspaceChanged` for whichever changed.
- **`request.send` errors.** Missing variables: `invalid_input`,
  `details: { missing: [names] }` (every name at once). Unknown environment:
  `invalid_input`, `details: { environment, available: [keys] }`. Bad
  template or URL, `{{$env.X}}` not allowed: `invalid_input`. No transport for
  the mode, unsupported `{{$name}}`: `unsupported`. Transport failure:
  `transport`, `details: { kind }` (`dns`, `connect`, `tls`, `timeout`,
  `too_many_redirects`, `invalid_request`, `other`), message masked. A host
  not enabled for impersonation or browser cookies is `transport` with
  `details: { kind: "invalid_request", host }` and a message naming the
  `dispatch browser ... allow` command (like in-page); without a
  `BrowserSession` service, either is `unsupported`.
  Cancellation: `cancelled`. Secret store failure: `failed`. An HTTP 4xx/5xx
  is a successful send.
- **Responses.** The `ResponseStore` service keeps the last 20 per
  (workspace, request), ids time-ordered (ULID-like). `response.get` text mode
  is lossy UTF-8 (`body_encoding: "utf8" | "utf8_lossy"`), and truncation to
  `max_bytes` (default 1 MiB) never splits a character; `offset` pages
  through a long body.
- **Inline response.** `request.send` returns the response with it, so a
  client tests an API in one call: `headers` (minus noise such as `date`,
  `server`, CORS and security-policy headers) and `body` as text, up to
  `max_body_bytes` (default 32 KiB; `body_truncated: true` when cut). Both are
  built from the *stored* (masked) response, so they are masked exactly like
  `response.get`'s, and `secrets_masked` says when masking replaced
  anything. A body that isn't UTF-8 is left out (read it with
  `response.get`, base64). `max_body_bytes: 0` returns the summary only; the
  app and the CLI pass it, since they read the body with `response.get`.

### Import and export actions (M3)

Also core actions (`actions/convert.rs`), on top of the pure conversions in
`dispatcher_core::convert`.

| id                  | effect | input | output |
|---------------------|--------|-------|--------|
| `import.curl`       | read   | `{ command, name?, credentials? }` | `{ request, warnings, credentials }` (nothing saved) |
| `request.from_curl` | write  | `{ workspace?, folder?, name?, command, credentials?, secret_env? }` | `{ id, request, revision, warnings, credentials }` |
| `request.from_inline` | write | `{ workspace?, folder?, name?, request: InlineRequest, credentials?, env?, secret_env?, dry_run? }` | `{ id?, request, revision?, env?, url_variable?, credentials, warnings }` |
| `request.to_curl`   | read   | `{ workspace?, id, resolve?, env?, vars?, reveal_secrets? }` | `{ command, warnings }` |
| `import.har`        | write  | `{ workspace?, path? \| content?, folder?, hosts?, methods?, content_types?, include_static?, keep_duplicates?, limit?, credentials?, secret_env?, dry_run? }` | `{ imported: [{ id?, name, method, url, entry }], total, skipped: {reason: n}, warnings, credentials, dry_run }` |
| `import.http`       | write  | `{ workspace?, path? \| content?, folder?, credentials?, secret_env?, dry_run? }` | `{ imported: [{ id?, name, method, url, line }], variables: [{ name, value?, line }], diagnostics: [{ line, kind, message }], warnings, credentials, dry_run }` |
| `export.http`       | read   | `{ workspace?, ids? \| folder? }` (neither: every request) | `{ content, ids, warnings }` |

- **Where the code lives.** Parsing and rendering are pure model conversion
  (text in, `Request` out) with no I/O and no new dependency, so they live in
  core as the `convert` module rather than a new crate: a
  `dispatcher-import` crate would depend on core only and add a crate
  boundary without isolating anything. The shell word splitter is
  hand-written: no shell-words crate handles bash's `$'...'` quoting (which
  Chrome's "Copy as cURL (bash)" uses), and turning `$TOKEN` into
  `{{TOKEN}}` needs the quoting context.
- **Parse vs. save.** `import.curl` is the read-only parse (preview, agents
  inspecting a command); `request.from_curl` saves, deriving the id like
  `request.create` (`folder/slugify(name)`, `-2`, … on collision). The
  default name is the method and path (`POST /users`).
- **cURL coverage.** `-X`, `-H` (`Name;` sends an empty header, `Name:` is
  cURL's "remove a default" and is skipped), `-d`/`--data`/`--data-ascii`/
  `--data-raw`/`--data-binary` (joined with `&`), `--data-urlencode`,
  `--json`, `-G` (data into the query), `-I`, `-u` (a Basic `Authorization`
  header), `-b` (a `Cookie` header), `-A`, `-e`, `--url`, `--url-query`,
  `--oauth2-bearer`, `-m` (timeout), `--max-redirs 0` (no redirects), short
  option clusters (`-sSL`) and attached arguments (`-XPOST`). `-L` and
  `--compressed` are no-ops (Dispatcher follows redirects and decompresses by
  default); output options are ignored. Everything else (`-F` until
  multipart lands, `-k`, proxies, `@file` data) is a warning, never a
  failure. The query string is split into `query` entries; a literal
  `{{name}}` in a command is a Dispatcher variable.
- **Body detection.** A JSON `Content-Type` (or none and JSON-shaped data)
  gives a JSON body; a form type (or none and `a=1&b=2` data) gives a form
  body; anything else a text body carrying its type. A `Content-Type` the
  body type implies exactly is dropped, so `to_curl` and `from_curl` round
  trip: `from_curl(to_curl(r)) == r` for requests in that canonical shape.
- **`request.to_curl`** keeps `{{variables}}` by default (literal query
  parts are percent-encoded, placeholders kept). `resolve: true` runs
  `prepare` like `request.send` (same errors, e.g. `details.missing`) and
  masks secret values as `••••`; `reveal_secrets: true` shows them and is
  refused (`denied`) to `Agent` and `Mcp` callers. Disabled entries are left
  out; a non-direct send mode is a warning.
- **HAR.** Entries become requests under `folder` (default `imported`).
  Skipped by default, counted in `skipped` by reason: static assets (Chrome's
  `_resourceType`, else the response type or URL extension), non-HTTP URLs,
  WebSockets and exact duplicates (method, URL, body). `hosts` (suffix
  match), `methods` and `content_types` (response type substrings) filter
  further; `limit` (default 200) caps the count. HTTP/2 pseudo-headers and
  `Host`, `Content-Length`, `Connection`, `Accept-Encoding` are dropped. A
  `path` must be absolute (the action may run in the daemon); the CLI reads
  the file and sends `content`.
- **`.http` files** (JetBrains HTTP Client, VS Code REST Client) are
  `import.http` and `export.http`, named like `import.har` because a file
  holds many requests (the issue proposed `request.import_http` /
  `request.export_http`; the `import.*` precedent won, and `export.http`
  pairs with it). Read: `###` separators, the `### Name` title (else
  `# @name`), `METHOD URL [HTTP/x]` (no method: `GET`), `?`/`&`
  continuation lines, headers, a blank line, the body (trailing blank and
  comment lines dropped). A commented-out header (`# Name: value`) is a
  disabled header, so export and import round trip it. `# @no-redirect` and
  `# @timeout N [ms|s|m]` are settings. Body types are detected as for
  cURL, except that without a `Content-Type` non-JSON text is a text body.
  `{{variables}}` are the same syntax and kept; `{{$uuid}}`-style dynamic
  values and `{{req.response...}}` references are reported. Everything
  else is a diagnostic with its line number, never an error: `@name = value`
  file variables (also in `variables`, values hidden for credential-like
  names, with a hint to define them in an environment or pass `--var`),
  other directives, pre-request scripts, response handlers (`> {% %}`),
  response references (`<>`), file bodies (`< ./file`, the body is dropped),
  output redirects (`>>`), multipart bodies (kept as text) and
  `WEBSOCKET`/`GRPC`/`GRAPHQL` requests (skipped). Credentials are scrubbed
  as for HAR. Export writes the body's `Content-Type` as a header and
  disabled headers commented out; disabled query parameters and form
  fields, send modes and browser cookies are warnings. `import(export(r))
  == r` for requests in the canonical shape.
- **`request.from_inline`** is what `dispatch get ... --save` calls: the
  inline request of `request.send`, saved with the same credential scrubber
  as the imports, and with its URL turned into `{{base_url}}/...` when it
  starts with the environment's `base_url` (`env`, else `secret_env`, else
  the default environment; then the manifest's `base_url`), at a path
  boundary only. `dry_run` reports the result without writing, so the CLI
  can ask before storing values.
- **What the scrubber covers.** Credential headers, query parameters and
  form fields; the URL's userinfo (the password, or a lone user, which is
  often a token: `url_password`, `url_user`); in JSON bodies (and text
  bodies typed JSON) the string values of keys `is_sensitive_key` matches,
  at any depth, edited in the text so formatting survives; in
  form-encoded text bodies (`-d 'a=b'`) the values of credential
  parameters. The stored value is the raw text (escaped or
  percent-encoded), which interpolation puts back verbatim.
  `convert::has_credentials` runs it on a copy, so the CLI warns for
  exactly what will be replaced. Anything else (a token in a path, an
  unusual key name) is written as typed.
- **Credentials** are handled as described in §9. When a variable name
  collides with a secret the environment declares, the scrubber asks the
  store (lazily, only for that name): a secret that already holds the same
  value is reused (the report says `existing: true`, nothing is stored), a
  declared secret with no value yet takes the name (and the value, with
  `secret_env`), and only another value moves on to `token_2`. So repeated
  imports or saves of one session don't pile up variables, and a fresh
  workspace's declared `token` is filled rather than shadowed.
  The comparison is only for the user's own clients: for agents and MCP
  clients names are reserved but values never compared, so the output
  (`existing`, `token` vs `token_2`) can't confirm a guessed secret.

### Environment and secret actions

| id                   | effect | input | output |
|----------------------|--------|-------|--------|
| `environment.get`    | read   | `{ workspace?, env }` | `{ workspace_id, env, environment: { name?, vars, secrets, network? } }` (secret names and descriptions only) |
| `environment.update` | write  | `{ workspace?, env, create?, name?, vars?: {name: value \| null}, secrets?: {name: { description? } \| null} }` | as `environment.get` |
| `secret.set`         | write  | `{ workspace_id, environment, name, value }` | `{ stored: true }` |
| `secret.delete`      | write  | `{ workspace_id, environment, name }` | `{ deleted: true }` |
| `secret.list`        | read   | `{ workspace?, env? }` | `{ workspace_id, secrets: [{ env, name, description?, source?, variable }], warnings? }` |

- `environment.update` edits through `toml_edit` like every save (comments
  kept), re-reads the file first, validates names against the
  interpolation grammar and emits `WorkspaceChanged` for the file. It never
  takes a value for a secret: values go only through `secret.set`.
  Changing where requests go (a var whose name looks like a URL or host,
  `base_url`, `api_host`, ..., or whose value contains `://`) or which
  secrets are declared could send a stored secret somewhere else, so for
  agents and MCP clients it is asked every time, with no session grant,
  even when a policy rule allows the action. This is the action's own hook,
  `Action::always_ask(&input) -> Option<String>`: the registry applies it
  after the policy (a deny still wins) and turns the decision into
  `AskScoped { scope: None }` with the changes in the prompt (`set var
  base_url = "https://..."`, `undeclare secret token`; values of
  sensitive-looking vars masked). Error messages never echo past an `=` in
  a name, so `token=VALUE` pasted as a name isn't repeated back.
- `secret.list` lists what the environments declare and, per name, which
  store holds a value (`SecretStore::locate`, which uses `contains`, so the
  keychain isn't asked for the value): `keychain`, `environment variable`
  (`variable` names it), `memory`, or no `source`. It is a read: agents
  and agent-driven CLI calls may run it (names and sources, never values;
  `dispatch secret list`, the status screen), unlike `secret.set` and
  `secret.delete`. It stays hidden from MCP.

## 5. Workspace file format

TOML, one file per request:
- TOML has comments, readable diffs and multi-line strings, and serde supports
  it fully.
- It is the format Rust developers already use.
- Writes go through `toml_edit`, so a file that a user hand-edited keeps its
  comments and key order. Plain `toml` is used for reading.

Alternatives considered:
- **`.http` (JetBrains/VS Code REST Client):** no structure for environments or
  metadata. It is offered as an import/export format instead (`import.http`,
  `export.http`; §4).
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
      folder.toml            # optional: folder display name and ordering (defaults later)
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

### `folder.toml` (`requests/users/folder.toml`)

```toml
name = "Users"                                  # display name; the directory name when absent
order = ["list-users", "create-user", "admin"]  # children by slug, shown and run first
```

- Both keys are optional. `requests/folder.toml` orders the top level (its
  `name` is ignored), which is how "Auth" goes before "Users".
- `order` lists children by slug: a request's file stem or a subfolder's
  directory name. Listed children come first, in that order (the first
  occurrence counts); unlisted ones follow in the default order, and
  unknown slugs are ignored.
- The default order differs by consumer, on purpose: the tree
  (`workspace.open`) puts folders first, then requests, each sorted by
  display name; runs (`dispatch run <folder>`, `dispatch ls`) go in path
  order. Both apply `order` first (`core::run_order` for runs).
- `workspace.open` reports it: `TreeNode::Folder` has the display `name`
  (its `path` keeps the directory) and the folder's `order`; the top-level
  `order` is the output's `order`.
- Like other files, unknown keys are kept on save
  (`Workspace::save_folder`) and reported as warnings, and a broken file
  is a diagnostic: the folder keeps its defaults. The daemon's watcher
  reloads it and emits `WorkspaceChanged`.
- Defaults shared by the folder's requests (headers, auth) are out of
  scope for now.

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
# profile = "chrome"              # impersonated only: chrome | edge | firefox | safari | opera | okhttp | chrome_149 | …
# cookies = "browser"             # none (default) | browser: add the cookies synced from your browser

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
trace = false                     # time DNS/TCP/TLS on a fresh connection (direct mode, §6)

[expect]                          # checks on the response (see below)
status = 201

[capture]                         # values for later requests of the same run
user_id = "$.id"
```

**Headers and query params are arrays, not maps.** Order matters, duplicate
names are legal in HTTP, and arrays allow the per-entry `enabled` flag.

**JSON bodies are stored as text, not as TOML tables.** Text keeps the author's
formatting and key order, keeps `null` (which TOML can't express) and diffs like
the JSON people paste.

`form` bodies use `[[body.fields]]` entries with `name`, `value` and `enabled`.

### Assertions and captures (`[expect]`, `[capture]`)

Issue #56. A request file says what its response must look like and what
to take from it, in two small tables meant to be written by hand or by an
agent:

```toml
[expect]
status = 201                  # or [200, 201], or "2xx" / "20x"
max_ms = 500                  # wall time of the send
body_contains = "ok"

[expect.headers]              # by name, case-insensitive
content-type = "~json"        # exact value, or "~regex" (searched, not anchored)

[expect.json]                 # by JSONPath (RFC 9535)
"$.id" = { exists = true }
"$.name" = "ada"              # shorthand for { equals = "ada" }
"$.items" = { type = "array", length = 3 }
"$.email" = { matches = "@" }

[capture]
token = "$.token"             # JSONPath into the JSON body
location = "header.Location"
session = "cookie.session"    # from Set-Cookie
id = { from = "$.id", secret = false }   # say whether it is a secret
```

- **JSON checks.** A table with any of `exists`, `equals`, `type`
  (`string`, `number`, `integer`, `boolean`, `array`, `object`, `null`),
  `matches` or `length` is a table of checks (every key must be one, so a
  typo is an error, and each key is its own result); any other value is
  compared with `equals` (to compare an object holding those keys, write
  `{ equals = { ... } }`). Numbers compare by value (`1` = `1.0`). A
  singular path (names and indexes only) compares the one value it
  selects; any other path (wildcards, filters, slices, `..`) compares the
  array of every node, so `"$.items[*].id" = [1, 2]` works. `null` can't
  be written in TOML: `type = "null"`. Expected values are literal (no
  `{{variables}}` yet).
- **Validation on load.** Bad status patterns, regexes, JSONPaths and
  capture sources fail the file's parse, so they show as diagnostics with
  a line and column (and as `invalid_input` from `request.update` or an
  inline send), never at send time.
- **Format.** New entries are written as `[expect.headers]` /
  `[expect.json]` / `[capture]` tables with inline values
  (`toml_merge::render_styled`, `InlineEntries`); hand-written inline
  tables (`json = { ... }`) keep their style through saves, like every
  other key. The `toml` crate has `preserve_order`, so checks run and
  report in file order. Maps that cross a JSON boundary (protocol,
  `request.update`) are ordered by key, since `serde_json` doesn't
  preserve order: that only affects where new entries land in a file.
- **Evaluation** (`dispatcher_core::expect::evaluate`) runs in
  `request.send` on the response as received (before masking, so a
  capture gets the real value), and its results are masked with the send's
  masker plus every secret capture of the run before they leave the
  action. `assertions` lists every check in file order (status, max_ms,
  body_contains, headers, json, then captures) as
  `{ check, target?, expected, ok, actual? }`; `actual` is only on
  failures, cut at 120 characters. A capture whose source has no value is a
  failed `capture` result. HTTP statuses stay successful sends: the action
  never errors on a failed check; callers decide (`dispatch run` exits 1).
- **Runs.** `request.send { run }` names a run (any string): the
  `CaptureStore` service keeps each run's captures in memory (64 runs at
  most, least recently used dropped; never on disk), and a send with the
  same `run` resolves them as `{{name}}`, just below invocation vars.
  `dispatch run` uses a fresh `dispatch-run-<uuid>` per run and calls
  `capture.clear` at the end; the app keeps one run per window until the
  environment changes. Without `run`, captures are reported but not kept.
- **Secrets.** A capture is a secret when `secret = true`, or, without
  `secret`, when its name or source looks like a credential
  (`action::is_sensitive_key` plus `session`, `jwt`, `auth` (not
  `author`), `credential`, `bearer`, `apikey`, `refresh`, ...), and every
  cookie. A secret capture resolves as `Resolved::Secret` (so it is in
  `PreparedRequest.secret_values`, redacted in messages), is added to the
  masker of every later send of the run whether used or not, and is masked
  in the very response it came from (the login's `"token": "••••"`).
  Outputs (`captures`, `capture.list`) never carry its value. An agent can
  therefore log in and use the token without seeing it. Same limits as
  §5 "Secret masking" (values under 6 characters are masked only in
  sensitive headers). A run's captures are usable by any caller that
  knows its name, like keychain secrets are usable by any send the policy
  allows. The approval policy resolves a send's target with the run's
  captures, exactly as the send does (§8b "Matching a request"): a host
  that comes from a capture is the caller's, so environment `allow` rules
  don't vouch for it (host rules match its parsed host; a secret capture
  in the host makes it unknown).
- **App.** The request editor's Expect tab shows both tables as
  `check / expected` rows (`status`, `max_ms`, `body_contains`,
  `header.<Name>`, `$.json.path` with a JSON value or plain text,
  `capture.<name>` with a source; `expect_rows.rs`), saved through
  `request.update`'s `expect` and `capture` (rows that don't parse aren't
  saved, and the tab says why). The response viewer shows the last send's
  results in its status line and a Checks tab; responses loaded from
  history have none (results aren't stored with responses).
- **JSONPath library: `serde_json_path`** (MIT, RFC 9535 compliant,
  maintained; nom + regex, both small, regex already in the tree). Nothing
  JSONPath-shaped was in `Cargo.lock`. `jsonpath-rust` pulls pest and
  predates the RFC's semantics; a hand-written subset would surprise
  agents writing filters such as `$.items[?@.id == 1]`.

### Environment file (`environments/dev.toml`)

```toml
name = "Development"

[vars]
base_url = "https://api.dev.example.com"

[secrets]
# Names only. Values live in the OS keychain under
#   service = "dispatcher:<workspace id>", account = "<env>/<name>"
token = { description = "API token for dev" }

[network]                          # optional; direct mode only (§6, "Networks at work")
# proxy = "http://me:{{proxy_password}}@proxy.corp.example.com:8080"   # or "system" (default) | "none"
# no_proxy = ["localhost", ".internal.example.com", "10.0.0.0/8"]
# ca_file = "certs/corp-root.pem"   # relative to the workspace root; ~/ allowed
# client_cert = "certs/me.pem"      # + client_key = "certs/me-key.pem"
# client_pkcs12 = "~/certs/me.p12"  # + client_pkcs12_password = "{{p12_password}}"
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
2. Run vars: values `[capture]` took earlier in the same run (`request.send.run`).
3. `.dispatcher/local.toml` `[vars]`: per-developer, gitignored.
4. Environment secrets: keychain, or env var `DISPATCHER_SECRET_<NAME>` for CI.
5. Environment `[vars]`.
6. Workspace `[vars]`.

The environment is the one passed in, else the manifest's
`default_environment`, else none; an unknown environment name is an error.
Only secrets the environment declares are looked up, lazily (only names a
request uses, so the keychain prompts only when needed). A declared secret
with no stored value doesn't resolve: lookup falls through to the lower
layers, and if nothing defines it, it is missing (never an empty string).

**Secret masking.** Secret values are wrapped in a `Secret` type. Its `Debug`
and `Display` are redacted, and `PreparedRequest.secret_values` lists every
secret value that went into the request (keychain and `DISPATCHER_SECRET_*`
secrets, synced browser cookies), so the UI, logs and the agent can mask
them as `••••` (`PreparedRequest::redact`).

A server can echo a credential back (an `/echo` endpoint, a debug page, an
error quoting the `Authorization` header). So the response is masked at the
source, before it is stored (`dispatcher_core::mask`): `request.send` builds
a `SecretMasker` from the prepared request, masks the response with it
(`MaskedResponse::new_off_thread`: bodies of 1 MiB or more on a thread of
their own, since core has no runtime) and stores the result
(`ResponseStore::insert_masked`). Reads never mask again.
- The guarantee: every value resolved from a secret source during a send is
  replaced with `••••` in the stored response's URL, redirect hops, headers
  and body. Sources: keychain and `DISPATCHER_SECRET_*` secrets, synced
  browser cookies that look secret, and credentials a transport adds itself
  and reports in `TransportResponse.secret_values` (the in-page transport's
  borrowed page `Authorization` over CDP). Everything that reads the store
  inherits it: `request.send` and `response.get` outputs (every body mode,
  base64 included), jobs, MCP results, the CLI's `--json` and human output,
  the app. Audit records hold inputs only (redacted, §8b).
- Our own messages and URLs (transport and session errors, the output URL,
  invalid-URL errors, the HTTP engine's errors) go through
  `PreparedRequest::redact` (`mask::redact_message`): each value raw at any
  length, plus its encodings, because HTTP clients quote the
  percent-encoded URL.
- Encodings: each value is matched raw, percent-encoded (upper- and
  lowercase hex), form-encoded, JSON-escaped, HTML-escaped (`&amp;`, `&lt;`,
  `&gt;`, `&quot;`, `&#39;`/`&#x27;`) and base64 (standard and URL-safe,
  padded or not); the token of a `Basic` `Authorization` header whose
  credentials contain a secret is masked too. Matching is one Aho-Corasick
  pass over the bytes; overlapping matches merge into one `••••`, so
  overlapping secrets leave no fragment.
- False positives: secrets shorter than 6 characters (`MIN_MASKED_LEN`) are
  masked only in response headers with a sensitive name (`Authorization`,
  `Set-Cookie`, ...; from 3 characters). Synced cookie values are masked
  only when they look secret (`looks_secret`: 16+ characters, or 8+ with
  letters and digits), so `theme=dark` or `lang=english` don't mangle pages.
- Bodies are rewritten only where a secret occurs; every other byte is kept,
  so a binary body without a secret is byte for byte and one with a secret
  keeps its other bytes.
- The original is kept next to the masked copy (only when masking changed
  something) for the user: `response.get { reveal_secrets: true }` returns
  it to `Caller::Ui` only (the app's "Show secrets" toggle) and is `denied`
  to the CLI, agents and MCP clients. `secrets_masked` says whether anything
  was masked. `Debug` of a stored response never shows the original.
- Limits: not caught are transformed secrets (hashes, signatures, HMACs,
  case changes, UTF-16, a base64 run that starts mid-value, other
  encodings), secrets the request didn't use (a server returning another
  credential), short cookie values that don't look secret, and in-page
  credentials Dispatcher never sees: the browser attaches the page's own
  cookies (HttpOnly ones included) and the extension path's session
  itself, so a page echoing those isn't masked.

### Secrets

Core defines `trait SecretStore { get, set, delete }` (plus `is_writable`),
keyed by `SecretKey { workspace_id, scope, name }` (the kernel's; `scope` is
a segment the product gives meaning to: Dispatcher's is the environment,
or `secrets`, `api-key`, `cookies` for its fixed namespaces). Core ships
`MemorySecretStore`, `EnvSecretStore` (the kernel's `EnvSecretStore<P>`,
reading `P::SECRET_ENV_PREFIX`; read-only; `DISPATCHER_SECRET_<NAME>`
with the name uppercased and non-alphanumerics replaced by `_`; a variable
that is set but empty counts as unset, so an unconfigured CI secret is
reported as a missing variable instead of sent as an empty credential) and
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

**Secret environment variables, one source of truth.** `DISPATCHER_SECRET_*`
always means the variables of the shell that ran the command, with or
without a daemon. The CLI's daemon connections (`backend::ForwardSecretEnv`,
also used by the status screen) attach `CallerSecretEnv::from_process_env()`
to every `actions.invoke`; the server puts it on the `Invocation`, the
registry on the `ActionContext`, and actions read secrets through
`ActionContext::secret_store()`, which asks the store for
`scoped_to_caller(env)`: `EnvSecretStore` returns a store over the caller's
variables, `ChainSecretStore` swaps its env members and keeps the rest
(keychain first, as in-process). So the daemon's own environment never
answers for a CLI call: `DISPATCHER_SECRET_TOKEN=x dispatch run r` sends
`x`, and with the variable unset it reports `token` missing, exactly as
`--no-daemon` does. Callers that send no `secret_env` (the app, MCP over
HTTP, old clients) keep the daemon's environment. The values never reach
logs, audit records or events: `CallerSecretEnv`'s `Debug` prints names,
and the audit record holds only the action input. A coding agent's CLI
calls forward them too: it is the user's shell environment, and an agent
can only supply a value it already knows (§8b, "Agent-driven CLI calls").
`dispatch secret set|rm` refuse to run for an agent caller.

**CLI.** `dispatch secret set NAME [--env ENV] [--description D]` reads the
value from a hidden prompt (`rpassword`) on a terminal, else from stdin;
a value given as an argument is refused with the reason (shell history).
It calls `secret.set` (keyed by the workspace id from `workspace.open`, so
no UUID is typed) and, if the environment doesn't declare the name yet,
`environment.update` (creating the environment only when the workspace has
none). `secret list [--env] [--json]` prints `ENV  NAME  SOURCE` from
`secret.list`, with the `dispatch secret set` command for unset ones;
`secret rm NAME [--undeclare]` calls `secret.delete` (and
`environment.update`). The environment is `--env`, else the default, else
the only one. No keychain (an env-only store) is exit 2 with the
`DISPATCHER_SECRET_<NAME>` alternative.

How the keychain store works (`windlass-keychain`; Dispatcher's wiring is
`dispatcher-host`'s `keychain.rs`, which passes `DISPATCHER`'s
`keychain_service`, `dispatcher`; `tests/keychain.rs` pins the service and
account of every kind of item Dispatcher saves):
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
  D-Bus Secret Service), the host uses an env-only chain: reads work through
  `DISPATCHER_SECRET_*`, and writes fail with `NoWritableStore`. It never
  panics. That is normal on a headless machine, so it is logged at debug
  level only (`-v` shows the platform error), not as a warning on every
  command: the status screen says it once (`keychain_unavailable`), and
  `dispatch secret set|rm` explain it in their error. The platform store is
  opened once per process (`platform_keychain` caches the result).
- Keychain calls block (a D-Bus round trip, an unlock prompt). Inside a
  multi-threaded tokio runtime they run under `block_in_place`; inside a
  current-thread runtime they run on a scoped thread. This also keeps the
  Linux store's own internal tokio runtime from being started inside ours.
- The store is the registry service keyed by the type `Arc<dyn SecretStore>`
  (`builder.insert_service::<Arc<dyn SecretStore>>(..)`); `request.send`
  reads it with `cx.service::<Arc<dyn SecretStore>>()`.

**Secrets follow the workspace id, so agents may only open known roots.**
A workspace id is a string in `dispatcher.toml`; a copy of a workspace (or
a directory an agent writes with someone else's id and its own `base`)
would read the same keychain secrets. The smallest robust fix, chosen over
re-keying secrets by root (which would break git worktrees and moved
checkouts, where sharing secrets is wanted):

- `KnownWorkspaces` (core service) remembers each root the user opened or
  created, or that an agent was allowed to open, with its id. The daemon,
  the CLI's embedded host and the app's persist it to `<state
  dir>/dispatcher/known-workspaces.json` (`HostBuilder::known_workspaces_file`);
  other hosts keep it in memory.
- For an agent's or MCP client's `workspace.open` (normally a free read),
  `InteractivePolicy` adds a fixed check (`fixed:known-workspaces`): a root
  known with the same id is allowed; a root whose id belongs to another
  known or currently open root is **denied** (only the user can open a
  copy); any other root **asks** (never grantable), with its path in the
  prompt. Two copies the user opened themselves (worktrees) are both known,
  so agents may open either.
- Not covered: secrets set for a workspace no Dispatcher host has opened
  since this was added, if an agent's copy is opened (asks) and approved;
  and an agent with file access editing a known workspace's environment
  file (as with any shell access, #55).

Browser cookies (M3) go in the same store, scoped per domain (service
`dispatcher:browser`, account `cookies/<domain>`; §8c).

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
    fn mode(&self) -> SendMode;     // Direct | Impersonated | InPage
    fn profiles(&self) -> Vec<TransportProfile> { vec![] }    // impersonated: browser profiles
    fn default_profile(&self) -> Option<String> { None }
    fn send(&self, req: PreparedRequest, cancel: CancellationToken) -> BoxFuture<'static, Result<Response, TransportError>>;
}
```

- **Placement and dispatch.** `Transport` lives in core. Modules register
  transports by mode, and `request.send` picks one from the request's `mode`;
  a mode with no transport returns `unsupported_mode`. `SendMode` stays a
  plain enum (it keys the `Transports` map); the impersonation profile
  travels as `PreparedRequest.profile`, from the request's `profile` field.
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
  - Every send records `total`, `ttfb` (until headers) and `download` (body).
    Without a trace, `ttfb` runs from the first hop's start to the final
    response's headers (connecting and redirects included).
  - **Trace mode** (`settings.trace = true` in the request file, or
    `overrides.settings.trace` on `request.send`; `dispatch run|get|… --trace`)
    sends a direct request on the **trace path** (`dispatcher-http`'s
    `trace` module): every hop opens a fresh connection by hand and times it.
    - DNS: `tokio::net::lookup_host` (getaddrinfo on tokio's blocking pool,
      as reqwest's default resolver); an IP literal is 0 ms.
    - TCP: the addresses are tried in order with `TCP_NODELAY`; the last
      error is reported. **Gap:** no Happy Eyeballs racing (reqwest starts
      the other address family after 300 ms), so a host whose first address
      blackholes waits for that connect to fail.
    - TLS: tokio-rustls with the client config reqwest builds by default:
      the installed crypto provider (else aws-lc-rs), TLS 1.2/1.3,
      `rustls-platform-verifier` with the same extra roots
      (`DirectConfig.extra_root_certs`, which also go to reqwest), ALPN
      `h2, http/1.1`.
    - HTTP: hyper 1.x's `client::conn` handshake, HTTP/2 when ALPN picked
      `h2` (plain http is HTTP/1.1, as with reqwest), wrapped in tower-http's
      `Decompression` as in reqwest's client (same `Accept-Encoding`, same
      decoding); `Accept: */*` and, over HTTP/1.1, `Host` are added when
      missing, as reqwest/hyper-util do.
    - Redirects, the body cap, cancellation (dropping the send aborts the
      connection task) and secret masking are the shared engine's;
      `timeout_ms` bounds every hop and the body read, as on the direct
      path. The shared transport suite runs against the trace path too.
    - Error kinds: lookup → `dns`, connect → `connect`, anything during the
      TLS handshake → `tls`, an invalid SNI name → `invalid_request`, HTTP
      handshake/protocol/body errors → `other`, the deadline → `timeout`.
      Messages read like reqwest's (`error sending request for url (…)`).
    - **Proxies:** each hop's URL is checked with hyper-util's system
      `Matcher` (`HTTP(S)_PROXY`, `ALL_PROXY`, `NO_PROXY`, macOS/Windows
      system proxies), the same one reqwest uses, or with the environment's
      `[network]` proxy (below). A proxied hop goes through the pooled
      reqwest client of the same configuration instead and the send reports
      no phases (the CLI says so). `proxy = "none"` is never proxied, so it
      is always traced.
    - Only direct mode is traced. Impersonated (wreq) and in-page/browser
      sends ignore the setting. Traced sends never reuse connections, so
      they measure a cold connection every time.
  - With a trace, `dns`, `connect` and `tls` (https only) are the final
    hop's, `ttfb` runs from the end of its connection setup (TCP, or TLS)
    to its headers, and `redirect_ms` covers every earlier hop.
    - The trace path records instants (hop start, resolved, connected,
      secured) and the engine turns them into back-to-back durations, so
      `redirect + dns + connect + tls + ttfb + download = total` exactly (up
      to float rounding). No time falls between phases, however loaded the
      machine: hyper's HTTP handshake (the HTTP/2 preface and SETTINGS
      write, spawning the connection task) and writing the request count
      toward `ttfb`, as curl's `starttransfer − appconnect` does; the hop
      setup before the lookup (proxy check, URL parse) counts toward
      `dns`, or toward `redirect` after redirects.
  - `dispatch … --trace` prints `dns 3 ms · connect 12 ms · tls 25 ms ·
    ttfb 40 ms · download 2 ms · total 82 ms` on stderr (after the summary
    for one-off requests, one line per request for `run`); `--json` /
    `-o json` carry the phases in `timing`. The app's response status line
    shows them when present; the request editor has no trace toggle yet
    (set `trace = true` in the file).
  - Dependencies: `hyper`, `hyper-util` (`client-proxy`, `client-proxy-system`,
    `tokio`), `http-body-util`, `tokio-rustls`, `rustls-platform-verifier`,
    `tower-http` (decompression) and `tower-service` are the copies reqwest
    already pulls in, at the same versions, so the trace path adds no new
    stack. `rcgen` is a dev-dependency only (a throwaway CA and server
    certificate for the local TLS test server; certificates valid 30 days,
    as macOS rejects server certificates valid for over 825 days).
- **Shared engine.** The redirect loop, timeouts, the body cap, timing,
  cancellation and secret masking live once in `dispatcher-http`'s
  `engine` module. A transport supplies an `Engine` that sends one hop with
  redirects off (`send_hop`) and a `HopResponse` (status, version, headers,
  final URL, remote address, body chunks), and maps its client's errors.
  Direct and Impersonated therefore follow exactly the same redirect,
  credential-stripping, timeout and body-cap rules; one test suite
  (`tests/suite`, a macro) runs against both. reqwest and wreq both use the
  `http` 1.x types, so the engine is written against `http::{Method,
  HeaderMap, StatusCode, Version}`.
- **Impersonated** (M4) uses `wreq` 0.16.5 with `wreq-util` 0.2.1 emulation
  profiles (both Apache-2.0; checked December 2026, still the current
  stable releases).
  - **Never wreq-util 0.1, 2.x or 3.0 RCs before rc.12**: those are
    GPL-3.0 or LGPL-3.0.
  - It is behind the cargo feature `impersonate` of `dispatcher-http`.
    `dispatcher-host`, `dispatcher-cli` and `dispatcher-app` forward it, and
    **it is off by default everywhere, release binaries included** (parked,
    §14): `cargo build --features impersonate -p dispatcher-cli`. Without
    it, `dispatcher_http::install` marks the mode unavailable
    (`Transports::set_unavailable`), so an impersonated send fails with
    `unsupported` and "this build of Dispatcher was compiled without
    impersonation; rebuild with --features impersonate". Until #59 the CLI
    and app turned it on by default; measured then on an M-series Mac:
    BoringSSL (`btls-sys`'s build script) took ~20 s of a clean dev build,
    and the release `dispatch` grew from 39.2 MB to 45.0 MB (+5.8 MB,
    unstripped).
  - Build needs: cmake, a C/C++ compiler, perl and libclang (bindgen). CI's
    `impersonate` job installs `cmake clang libclang-dev` on Linux.
    wreq's MSRV is 1.98.
  - BoringSSL and reqwest's aws-lc both link fine: aws-lc prefixes its
    symbols.
  - `ImpersonatedTransport` keeps one pooled `wreq::Client` per profile,
    built on first use with the emulation, redirects off and no cookie
    store. The profile's default headers (`User-Agent`, `Accept`,
    `sec-ch-ua`, …) are the base; the request's own headers replace them by
    name. No `dispatcher/<version>` user agent is added.
  - **Profiles.** `profile = "<name>"` accepts every `wreq-util` profile by
    its serde name (`chrome_149`, `firefox_151`, `safari_26.4`,
    `okhttp_5`, …; case-insensitive, `-` for `_`), plus one alias per
    family, `chrome`, `edge`, `firefox`, `opera`, `safari`, `okhttp`, for its
    newest desktop version (the last `<family>_<digit>…` variant, so not
    `safari_ios_*` or `firefox_private_*`). No profile means `chrome`. An
    unknown name is `invalid_request`. The platform is wreq-util's default
    (macOS). `transport.list` (read) lists the installed modes and, for
    impersonated, the default profile, the aliases with what they stand
    for, then every profile: the app, the CLI and agents discover them
    there. `Transport::profiles()` / `default_profile()` (core, default
    empty) carry them. The app's request editor has a mode select and, for
    impersonated, a profile select with the family aliases (a versioned
    profile written in the file is kept); `dispatch run --profile NAME`
    implies `--mode impersonated`.
  - **Error mapping** is Direct's order (timeout, builder, dns, tls,
    connect, redirect, other); TLS is `is_tls()` or a BoringSSL error type
    (`btls::ssl::Error`, `ErrorStack`, `X509VerifyError`) in the cause
    chain, else the innermost message.
  - Tests: the shared suite against wiremock (plain HTTP, so HTTP/1.1),
    plus browser headers and profile choice. The fingerprint itself is the
    ignored `fingerprint_matches_the_profile` test, which runs against
    `DISPATCHER_FINGERPRINT_URL` (e.g. `https://tls.peet.ws/api/all`).
  - Use it for your own apps and authorized testing; it needs per-domain
    enablement (below and §9).
- **Per-domain enablement and browser cookies (M4).** Core defines the
  `BrowserSession` trait (`core::session`): `check(host, DomainUse)` and
  `cookies(url, caller) -> Vec<SessionCookie>` (values are `Secret`s).
  `dispatcher-browser` implements it (`SyncedSession`) over `browser.toml`
  and the synced jar, and registers it as the service
  `Arc<dyn BrowserSession>`; `request.send` consults it, so `dispatcher-http`
  still depends on core only and every transport gets the same rules.
  - `mode = "impersonated"` needs `impersonate = true` for the URL's host
    in `browser.toml` (`dispatch browser impersonate allow <domain>`,
    user-only like in-page; §8c).
  - `cookies = "browser"` (a request field, default `none`; also
    `overrides.cookies`, `dispatch run --browser-cookies`, the editor's
    "Browser cookies" box) adds the cookies synced for the URL to the
    `Cookie` header, after any the request wrote, for direct and
    impersonated sends. It needs cookie consent (`cookies = true`) for the
    host's most specific `browser.toml` entry; the cookies come from the
    jars of every cookie-enabled entry covering the host, filtered like a
    browser: a `.domain` cookie matches subdomains, others are host-only;
    RFC 6265 path-match; `Secure` only over https (or localhost); expired
    ones dropped; longer paths first. In-page sends ignore it (the tab
    sends its own).
  - Their values join `PreparedRequest.secret_values`, so they are masked
    as `••••` in every message, error, output and record like secrets. They
    never reach workspace files or response records (the stored response
    holds the server's headers, not ours), and `SessionCookie`'s `Debug`
    hides them.
  - Redirects: the `Cookie` header is set for the first URL and stripped on
    a cross-origin hop (engine rule); cookies of the new origin are not
    added (deferred).
  - Each cookie use is audited as `browser.cookies.use` with the real
    caller, the host and the count (never names or values), and agents
    are asked first (§8c, "Policy and audit").
- **Networks at work** (#57): see the subsection below.
- **In-page** (M3) is implemented by `dispatcher-browser`, which registers a
  transport. It sends `PreparedRequest` to the extension and runs `fetch`
  inside a tab of the target site (§8c); without an extension tab on the
  origin it falls back to a CDP session's tab (M4, §8d).

### Networks at work: proxies, custom CAs, client certificates, `doctor`

Corporate networks put a proxy (often configured by a PAC file), TLS
inspection with an internal root CA, mTLS services and VPN-only hosts
between Dispatcher and the API. The default path has to work there
unchanged; anything else is an environment's `[network]` table, and
`dispatch doctor` explains failures.

- **What reqwest does by default** (reqwest 0.13.5, hyper-util 0.1.22's
  `Matcher::from_system`, checked December 2026). Proxy settings are read
  **once, when a client is built**: the daemon keeps what it saw at start.
  - Variables, uppercase first: `HTTPS_PROXY`/`https_proxy` for https URLs,
    `HTTP_PROXY`/`http_proxy` for http, `ALL_PROXY`/`all_proxy` as the
    fallback for both; `NO_PROXY`/`no_proxy` lists bypasses (comma-separated;
    a domain matches itself and its subdomains, a leading dot is the same;
    IPs and CIDR ranges; `*` for everything). A proxy value without a scheme
    means `http://`; userinfo becomes `Proxy-Authorization: Basic`. `socks*`
    schemes are parsed but reqwest is built without its `socks` feature, so
    they fail. With `REQUEST_METHOD` set (CGI, "httpoxy") all variables are
    ignored.
  - macOS (`client-proxy-system`, on by default): the System Settings HTTP
    and HTTPS proxies (`SCDynamicStore`), each only when its variable is
    unset; `NO_PROXY` still applies to them. **Not read:** PAC files
    (`ProxyAutoConfigURLString`), automatic discovery (WPAD), the "Bypass
    proxy settings for these hosts" list and SOCKS proxies. Windows reads
    the registry's `ProxyServer`/`ProxyOverride`. Linux: variables only.
  - Kerberos/NTLM proxy authentication is not supported (Basic only); a
    local helper (cntlm, px) is the workaround, as for curl.
  - Trust: `rustls-platform-verifier`, so on macOS the keychains' roots and
    trust settings are used. **Installing the company root CA in Keychain
    Access (System keychain, "Always Trust") is enough**; nothing else
    needs configuring. On Linux the system bundle (`update-ca-certificates`),
    on Windows the certificate store.
- **`[network]`** (`model::NetworkSettings`, additive: every key optional,
  skipped when empty; impersonated and in-page sends ignore it, in-page
  because the browser has its own network settings):
  - `proxy`: `"system"` (default, the behaviour above), `"none"` (never a
    proxy, whatever the variables or the OS say) or an `http(s)://` URL
    (`host:port` gets `http://`). A password in it must come from a secret:
    `prepare` checks that the URL's password equals a value it resolved from
    the secret store, else `invalid_input` naming `{{proxy_password}}` (the
    value is never echoed). `no_proxy` (a list, `NO_PROXY` syntax) needs a
    proxy URL: with the system proxy, `NO_PROXY` is the place.
  - `ca_file`: a PEM bundle added to the platform roots (and to
    `DirectConfig.extra_root_certs`) for the pooled client and the trace
    path. No PEM block is an error that says how to convert a DER file.
  - `client_cert` + `client_key` (PEM; PKCS#8, PKCS#1 or SEC1; an encrypted
    key is refused with the `openssl pkey` command to decrypt it), or
    `client_pkcs12` with `client_pkcs12_password`, which must be a secret
    (`{{p12_password}}`). PKCS#12 is read by `p12-keystore` (pure Rust;
    its `pbes1` feature reads the 3DES/RC2 files macOS Keychain exports).
    The key must match the certificate (`CertifiedKey::from_der`).
  - Values may use `{{variables}}` (missing ones are reported with the
    request's). Relative paths are resolved against the workspace root
    (`Scope::with_root`; without a root, a relative path is an error), `~/`
    against `HOME`. The rendered table travels as
    `PreparedRequest.network` (`core::network::NetworkConfig`, whose `Debug`
    hides the proxy password and the PKCS#12 password; both are in
    `secret_values`, so every message and response is masked for them).
  - No action edits `[network]`: changing the proxy or the trusted roots
    can redirect or intercept traffic, so for now it is a hand edit, like
    the policy file. `environment.update` keeps it as is.
  - `request.to_curl --resolve` adds `--proxy`/`--noproxy`, `--cacert` (with
    a warning: curl then trusts only that file) and `--cert`/`--key` or
    `--cert-type P12`.
- **How the direct transport applies it** (`dispatcher-http`'s `network`
  and `tls` modules). A request with the default config uses the shared
  client, unchanged. Otherwise `NetClients` keeps one reqwest client and
  one trace config per configuration, keyed by a hash of the proxy, the
  paths and each file's size and modification time (editing a certificate
  takes effect on the next send; at most 16 are kept). Both share one
  `rustls::ClientConfig` built like reqwest's default (provider, versions,
  ALPN `h2, http/1.1`, platform verifier with the extra roots) plus a
  client-certificate resolver, handed to reqwest with
  `tls_backend_preconfigured`. The proxy is reqwest's `Proxy::all(url)`
  with `NoProxy`, or `no_proxy()` for `"none"`; the trace path's matcher is
  built from the same settings. File and key errors are
  `invalid_request` naming the key and path, never key material.
- **Errors explain themselves.** A TLS error whose cause is an unknown
  issuer, or a server refusing the client certificate, gets a hint
  appended (`(hint: certificate signed by an unknown authority: is your
  company's root CA installed …? `dispatch doctor URL` checks the
  connection, see https://dispatche.rs/guides/work/)`), on both paths.
- **`network.diagnose`** (core action, `External`; hidden from MCP's core
  tools) resolves the workspace, environment and URL like `request.send`
  (`{ url?, workspace?, env?, vars?, timeout_ms? }`, 10 s per step) and calls
  `Transport::diagnose` (default: unsupported; the direct transport
  implements it in `diagnose.rs`). Secret values are masked in every string
  of the report (`Diagnosis`: `ok`, `checks[] { name, status:
  ok|warn|fail|skipped, summary, hint?, ms? }`, `proxy_env` (the sending
  process's variables, passwords masked), `chain[] { subject, issuer,
  not_before, not_after }`). Steps:
  1. Configuration: `system_proxy` (macOS only, when a PAC file or WPAD is
     on and `HTTPS_PROXY` isn't set: a warning that Dispatcher doesn't run
     them; an HTTPS system proxy with a bypass list and no `NO_PROXY`: a
     warning that the list isn't used), `ca_file` (count and subjects,
     expired ones), `client_cert` (subject, expiry: fail when expired, warn
     within 14 days). Without a URL it stops here, with a `proxy` summary.
  2. `proxy`: which proxy applies to the URL and where it comes from
     (variables, the OS settings, `[network]`).
  3. `dns` and `tcp` to the server, or to the proxy; refused, unreachable
     and silent (timeout) connections get different hints (wrong port,
     VPN, firewall; "HTTPS_PROXY is not set" when no proxy is involved).
  4. `proxy_connect`: our own `CONNECT host:port` with the intercept's
     `Proxy-Authorization`; 407 (with or without credentials), 403 and
     other answers are explained. `https://` proxies skip to step 6.
  5. `tls`: a handshake with the same roots and client certificate, through
     a verifier that records the chain before delegating, so the chain is
     shown even when it is rejected (issuer of a TLS-inspecting proxy:
     "certificate signed by an unknown authority (issued by …)"). It
     records whether the server asked for a client certificate and, when
     it did, reads briefly so a TLS 1.3 server's post-handshake refusal
     shows up here; asked without one configured is a warning.
  6. `http`: a `HEAD` through `DirectTransport::send` itself (no redirects),
     so the real path is checked end to end.
  `dispatch doctor [URL] [--env E] [--var k=v]... [--timeout SECS]
  [--json]` prints one line per check with its hint and the chain; exit 0
  when nothing failed. Through a daemon, it compares the daemon's
  `proxy_env` with its own variables and, when they differ, says to restart
  the daemon (`dispatch daemon stop`) or use `[network]`.
- **Not done:** PAC evaluation and WPAD, Kerberos/NTLM proxies, SOCKS,
  `[network]` at the workspace level, applying it to impersonated sends, an
  app editor for it, using it from the status screen.
- Dependencies: `p12-keystore` 0.4 (MIT/Apache-2.0, RustCrypto), whose
  `x509-parser` 0.18 we also use for certificate summaries, and on macOS
  `system-configuration` 0.8 (already in the tree through hyper-util) for
  the PAC/bypass settings; read by key name, as reading the exported
  constants would need `unsafe`. Tests use a local CONNECT proxy, a rustls
  server under an `rcgen` CA, an mTLS server and a `p12-keystore`-written
  PKCS#12 (`dispatcher-http/tests/network.rs`), no external network.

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
- **Occluded windows (#16).** On macOS a window that is fully covered,
  minimized or on another Space draws no frames: gpui 0.3 stops its display
  link on `windowDidChangeOcclusionState` and reports
  `WindowVisibility::Hidden`. Entity updates and `cx.notify()` still run and
  mark the window dirty; when it becomes visible again the display link
  restarts and the next tick draws the latest state (within one frame,
  ~10 ms in the repro). This is the intended behaviour, so the app adds no
  workaround. A screenshot of a covered window (`screencapture -l`) shows its
  last presented frame, which is what made it look frozen. The
  `occlusion_repro` example in `dispatcher-app` (`cargo run -p
  dispatcher-app --example occlusion_repro`) checks this after a gpui bump.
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
  - It ships breaking releases weekly, so all use of it stays inside two
    `ui/` modules, which keeps the blast radius small: `windlass-ui/src/ui/`
    (the shared widgets, dialogs, notifications and the dark theme) and
    `dispatcher-app/src/ui/`, which re-exports it and adds what only
    Dispatcher draws (method badges, status colors, `{{variable}}`
    highlighting, the response body viewer).
- **The shell: `windlass-ui` (W2-C).** What any Windlass app's window needs,
  without a product word in it, so the next app (Quarry) reuses it:
  - `ui`: the gpui-component wrapper above.
  - `palette`: `Palette<C>` over `PaletteEntry<C>` (`C` is the app's command
    type; `PaletteEntry::action` makes a registry action's row), the fuzzy
    filter, and `skeleton` for the input dialog. Dispatcher's
    `palette.rs` keeps its UI commands, the entries list and the input
    inference (`request_id`, the browser `domain`).
  - `approvals`: `ApprovalStack`, the countdown, caller labels, the
    session-scope button and the card keys (`AllowOnce`, `DenyApproval` in
    the `ApprovalCard` key context; GPUI names `windlass::AllowOnce`). The
    product hook is the `ApprovalPresenter` trait: caller labels (Dispatcher
    adds "Chrome extension"), `confirmation` (Dispatcher's browser-consent
    card: title, note, Confirm / Decline) and error wording
    (`present::error_summary`). Dispatcher's `approvals.rs` is that
    presenter and `approvals::stack(api)`.
  - `status`: `BackendMode` (re-exported as `api::BackendMode`), the bar,
    the lamp, the daemon/embedded indicator and the approvals badge.
    The browser indicator stays in the app.
  - `ActionClient`: how shell views invoke actions; `Api` implements it.
  - Stayed in the app: requests, responses, environments, the sidebar, the
    browser bridge, the agent panel, `Api` (daemon startup through the
    bundled `dispatch`) and the Settings window, whose sections run
    `dispatch` and edit Dispatcher's config; a generic Settings frame waits
    for a second app to shape it. The theme is gpui-component's dark theme,
    set in `windlass_ui::ui::init`; brand tokens are not applied yet.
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
    - The method select lists the standard methods, the request's own
      method when it is a custom one (`PROPFIND`), and "Custom…", which
      swaps in a text field: Enter validates it with `Method::new` (an
      invalid method shows a hint and is not saved), Escape or leaving
      the field cancels. Sidebar badges show custom methods in a neutral
      tone, cut to five characters (`PROP…`).
    - The URL input colors its `{{variables}}` (`interpolate::parse`
      ranges, drawn as input text decorations): names the workspace
      `[vars]`, `local.toml` or the selected environment's `vars` and
      declared `secrets` define are tinted; others (and unsupported
      `{{$name}}`s) get the warning color, a wavy underline and a hint line
      under the URL. An invalid template stays plain text with an
      "Invalid template" hint. The names come from `workspace.open`
      (`vars`, `environments[].vars`/`secrets`, names only) and are pushed
      to the editor when the workspace, the environment select or the
      workspace files change (`WorkspaceChanged` refreshes the tree and
      the names).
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
    - **Search** (⌘F, context `ResponseViewer`): a bar over the body with
      a query field, `n of m`, previous/next and close. Enter and
      Shift-Enter step through matches, Esc closes and returns focus to
      the body; matching is case-insensitive. The body editors are not
      `searchable`, so their own ⌘F reaches the viewer instead of
      gpui-component's built-in panel; the bar drives the editor's search
      engine (`set_search_query`, `next_search_match`), which highlights
      and scrolls. Its Aho-Corasick scan of a 2 MiB body runs on the
      foreground per keystroke (about 70 ms for 2 MiB in a debug build,
      layout included); move it off-thread if release builds stutter. The request editor's body editors keep
      the built-in panel.
  - `CommandPalette`: lists `backend.specs()` (title, id, side effect) plus
    UI actions (Open Workspace, Toggle Sidebar, Focus URL), with our own
    fuzzy filter (gpui-component's `Command` with local filtering off). A
    chosen registry action gets `workspace`, `id` (for `request.*`),
    `request_id`, `env`, `path` and, for `browser.*`, `domain` (the open
    request's host, when its URL is literal) from context. If required fields are
    still missing it opens a JSON input pre-filled with a skeleton of the
    schema's required properties. The result or error is a notification.
    Two entries act on the clipboard (M3): "Copy as cURL" (the
    `request.to_curl` spec; also `Invoke { id: "request.to_curl" }` without
    input) renders the open request with `{{variables}}` kept and writes
    the command to the clipboard; "Import cURL from Clipboard" (a UI
    command) sends the clipboard's text to `request.from_curl` in the open
    request's folder, then selects the new request and notifies the
    variables its credentials became.
  - `ApprovalStack` (M2, `windlass_ui::approvals`, Dispatcher's presenter in
    `approvals.rs`): non-modal cards at the bottom
    right, one per pending approval from any caller. A card shows the caller
    (`Agent · <session title>`, `MCP client · <name>`), the action's spec
    title and id, the policy summary (for a request: method, URL,
    environment, workspace and the rule that asked; a long session scope is
    spelled out under it), the redacted input as pretty JSON
    (collapsed by default), a countdown to `expires_ms`, an optional deny
    reason, and **Allow once**, **Allow for session**, **Deny**. They call
    `approval.respond` as the window's `Ui` caller. Cards come from
    `ApprovalRequested` and from `approval.list` (at startup and whenever
    the event stream lagged), and leave on `ApprovalResolved`, whoever
    answered (another window, `dispatch approvals`, expiry); a `not_found`
    answer means someone was first and just drops the card. A status-bar
    badge shows the pending count and focuses the oldest card. A consent
    change from the browser popup (`is_consent`, §8c "Confirming consent
    from the popup") renders as a confirmation: caller "Chrome extension",
    title "Confirm a browser consent", a reminder to confirm only what the
    user just asked for, **Decline** / **Confirm**; its arrival brings the
    app to the front (`cx.activate`, `activate_window`) with the card
    focused.
  - **Browser indicator** (M3, `browser_status.rs`): a status-bar dot and
    `browser` label (green when the extension is connected, grey when not,
    red with `rec N` while capturing), with a tooltip saying what to do
    next. It comes from `browser.status` at startup and after lagged
    events, then from `BrowserChanged`; a daemon without the browser
    module (`not_found`) shows none. Running CDP sessions (M4) show in the
    label and tooltip. Every `browser.*` action is in the palette. A captures panel and domain toggles are deferred (§8c).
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
      the workspace), so the first frame shows them, even for a window that
      opens behind others and draws nothing more until uncovered (#16).
      Loading a session whose run is
      still going keeps its open tool calls running and re-applies pending
      approvals to them.
    - API key: a masked dialog calls `secret.set { workspace_id:
      "providers", environment: "api-key", name: "anthropic", value }`
      (the keychain entry `dispatcher:providers` / `api-key/anthropic` the
      agent reads first). The key is never shown or logged. Without the
      action (`not_found`) or a store that can save (`unsupported`) the
      dialog says "secret storage unavailable".
  - **Settings window** (`settings/`): ⌘, from any window (a binding with
    no key context), Dispatcher > Settings… in the app menu (the app now
    sets a menu: Settings…, Quit ⌘Q), the toolbar's gear and the palette.
    One window; ⌘, again brings it to the front. A left nav (the active
    item marked in signal yellow) over these sections, in this order:
    - **General**: version and build id, which backend runs actions, the
      app config path, and **Check for updates**. The check runs only on a
      click (the app makes no update check of its own): an inline
      `request.send` GET of GitHub's latest-release JSON, then
      `response.get`; a newer release shows `brew upgrade --cask
      dispatcher` (copyable) and the DMG link.
    - **Daemon**: `dispatch daemon status --json` (running, pid,
      version+build, exe, uptime, clients, workspaces, jobs, socket, log
      file with Reveal), Start / Stop / Restart through `dispatch daemon
      start|stop|restart`, and "Restart to finish updating" when the
      status says the daemon is outdated. With jobs running, Stop and
      Restart need a second click ("… and cancel jobs"). The command and
      the reconnect that follows run on a thread of their own, so closing
      Settings half-way can't leave the app on a dead client. When the app
      is embedded after a Stop and a daemon runs again (the browser's
      native host starts one), "Use daemon" moves the app onto it. These are the bundled
      `dispatch`'s commands, not actions: the registry lives in the
      daemon, so it can't start one that isn't running, and stopping it
      ends the connection the call came in on. Each runs on its own
      thread.
    - **Browser extension**: `browser.status` (connected or the hint), a
      Chrome Web Store button (`WEB_STORE_URL`; the listing is live once
      the store's review passes),
      `browser.host.status` per browser with Install / Repair / Uninstall
      (`browser.host.install|uninstall`), and the domains of
      `browser.domains` that have any permission, each as a chip that
      calls its `browser.<what>.revoke`. `install_problem` (an app run
      from its disk image or a translocated copy) is shown instead of the
      install buttons.
    - **Use with your agent**: a select of coding agents (Claude Code,
      Codex, Grok Build, Cursor, VS Code, other) and an HTTP toggle render
      `dispatch mcp config --client <c> [--http]` (the CLI owns the
      formats). Bearer tokens are masked in the view until "Show token";
      Copy copies the real text and then says "Copy (includes token)". Then whether `127.0.0.1:7377` listens, and `mcp.servers`
      with Reload (`mcp.reload`); embedded hosts have no MCP clients
      (`not_found`), which reads "runs in the daemon".
    - **Approvals**: the rules in evaluation order (`policy.rules`, user
      rules with Remove via `policy.remove`, the policy file with Show
      file, its parse error if any), then the session grants
      (`approval.grants`, each with its scope and Revoke via
      `approval.revoke`).
    - **Advanced**: "Show built-in agent" (off by default; parked, §14),
      kept as `show_agent` in `app.json` and a `ShowAgent` global the main
      window observes. Off, the window has no agent panel, toolbar button,
      ⌘I or agent palette entries, and the next section is not listed.
    - **Built-in agent**, last and low-key (the app doesn't push it; only
      listed with "Show built-in agent" on):
      `agent.credential_status` per provider (source only), Set key… (a
      masked dialog straight into `secret.set` at the location the status
      gives; each dialog has a fresh input, cleared however it closes) and
      Remove (`secret.delete`), model and effort through `agent.configure`.

    Sections read on open and again when shown, except the agent's
    credentials, read only when that section is shown; `BrowserChanged`
    reloads the browser section. A Settings global is set before the
    window opens, so a double ⌘, opens one window.
  - **Environment editor** (`environments/`, #64): a window of its own,
    opened by the last entry of the toolbar's environment select
    ("Edit environments…", which then puts the previous environment back),
    an "Environments…" button when the workspace has none, or the palette.
    One window, like Settings; opening it again points it at the main
    window's workspace and environment. A left nav lists the environments
    (display name, key, `default` tag) and "New environment"; the content
    shows, for the selected one:
    - **Variables**: the display name and one row per var (name, value,
      remove), `base_url` first, "Add variable". Edits are checked as they
      are typed (the interpolation name grammar, duplicates; a name with
      `=` is refused without echoing what follows) and saved with ⌘S,
      Enter or Save as one `environment.update` with only the difference
      from what was loaded (a rename is a removal plus an addition), so
      changes made elsewhere to other vars survive. Server errors show
      under the group.
    - **Secrets**: name, description and a source badge from `secret.list`
      (`keychain`/`memory`, `env` naming `DISPATCHER_SECRET_<NAME>`, or
      `unset`). Set… (Replace… when stored) opens the masked secret dialog:
      Enter or Save sends the value to `secret.set`, the input is cleared
      however the dialog closes and each dialog gets a fresh input. Remove
      (stored values only) asks for confirmation, then `secret.delete`; the
      declaration stays. "Add secret" declares a name (and description)
      through `environment.update`, then opens Set…; × undeclares it.
    - **Network**: a read-only summary of `[network]` (a literal password
      in a proxy URL or `client_pkcs12_password` is masked, `{{vars}}`
      shown as written) with "Edit in file", which opens the TOML in the
      system editor: network settings are edited by hand only.
    - **New environment**: key (checked like a file name; an existing key
      is refused), optional display name and "Copy from" (vars and secret
      declarations, never values), through `environment.update { create:
      true }`.

    `WorkspaceChanged` for `environments/*` refreshes the list (the main
    window's select follows too), and for the shown file rereads it. With
    unsaved edits the rows are kept and a banner says the file changed on
    disk (Revert rereads it). Esc closes the window, and ⌘S saves (context
    `Environments`); with unsaved edits, Esc or switching environment only
    warns the first time. There is no default-environment toggle: no
    action changes `default_environment` of an existing workspace yet, so
    the default is only shown. Debug builds: `DISPATCHER_DEBUG_ENVIRONMENTS=
    <env>|new|<env>#<secret>` opens it at launch, for screenshots.
  - **Swapping the backend.** `Api` clones share one connection behind a
    lock (`Api::reconnect(Target)`, a `tokio::sync::watch` generation).
    Each reconnect takes a sequence number; a result that a later
    reconnect superseded is dropped.
    After Settings starts or restarts the daemon the app connects to it;
    after Stop it moves to a new embedded host (unless
    `DISPATCHER_NO_DAEMON` pins it there). `DispatcherApp`'s event loop
    watches the generation: on a swap (or a stream that ended) it
    subscribes to the new backend, reopens the workspace there and
    resyncs everything, as after lag. An agent run in flight died with
    the old backend: the panel ends it with an "interrupted" note.
  - Debug builds only: `DISPATCHER_DEBUG_SETTINGS=<section>` opens
    Settings on that section at launch, for screenshots.
- **Keymap.** Defaults are defined in code as `KeyBinding`s: ⌘↵ is
  `dispatcher::Invoke { id: "request.send" }`, ⌘. cancels the send (through
  the invocation's `CancellationToken`), ⌘K / ⌘⇧P open the palette, ⌘B
  toggles the sidebar, ⌘L focuses the URL, ⌘O opens a workspace, ⌘I toggles
  the agent panel (only with "Show built-in agent" on), ⌘, opens Settings and ⌘Q quits (both in every window).
  ⌘F in the response viewer (`ResponseViewer`) searches the body. In a
  focused approval card (context `ApprovalCard`) ⌘↵ allows once and ⌘⌫
  denies; in the agent panel (`AgentPanel`) ⌘↵ sends
  the prompt. These nested contexts win over the app's ⌘↵. Ctrl replaces ⌘
  off macOS. A user keymap JSON file in the platform config directory loads
  later.
- **Large responses.** Pretty-printing and parsing run on the background
  executor. The viewer fetches at most 2 MiB of a body and says when it is
  truncated.
- **gpui-component notes.** `InputState::set_value` emits no `Change`
  event, which is what lets programmatic loads skip the save path. Enter in
  a dialog's input confirms the dialog (`on_ok`, then `on_close`) before
  the input's `PressEnter` reaches subscribers, so a dialog that must act
  on Enter does it in `on_ok` (the secret dialog does).
  Notifications and dialogs need the window to be wrapped in `Root`, tests
  included.

## 8. CLI

```
dispatch                                     # status screen: workspace, daemon, browser, agent; next steps (--json)
dispatch get|post|put|patch|delete|head URL [ITEM]... | send METHOD URL [ITEM]...   # one-off request
         [-d BODY|@file|@-] [-H 'N: v']... [-q n=v]... [-X METHOD] [-i] [--json] [--raw] [-s]
         [-o FILE|json] [--fail-on-status 400]
         [--timeout SECS] [--no-follow] [--env NAME] [--var k=v]... [--workspace DIR] [--save [ID]]
         [--mode M] [--profile P] [--browser-cookies] [--trace]
         # ITEM: Header:value | name==value (query) | field=value | field:=json (JSON body)
dispatch ls [FOLDER] [--json] [--workspace DIR]   # saved requests, tree order
dispatch status [--json] | setup [--print|--yes] | open [WORKSPACE] | completions SHELL
dispatch doctor [URL] [--env E] [--var k=v]... [--timeout SECS] [--json] [--workspace DIR]   # network.diagnose
dispatch help [COMMAND...|agents]            # `help agents`: the guide for coding agents
dispatch run <TARGET>... [--env NAME] [--var k=v]... [--workspace DIR]
             [--fail-on-status 400] [--output human|json | --json] [--parallel N] [--show-body]
             [--mode direct|impersonated|in-page] [--profile NAME] [--browser-cookies]   # M4: overrides for every target
             [--watch]                       # re-run on workspace changes until Ctrl-C
             [--trace]                       # settings.trace for every target: phase line on stderr
             [--report junit=PATH]           # JUnit XML: a test case per request, failed checks as failures
             # [expect] failures fail a request (exit 1; an expected status replaces --fail-on-status);
             # human output lists each failed check, --output json carries `assertions` and `captures`
dispatch init [DIR] [--name NAME] [--example]   # workspace.create (or the demo workspace), then next steps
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
dispatch approvals [list [--json] | watch [--rex] | allow <ID> [--session] | deny <ID> [--reason R]
                    | grants [--json] | revoke <GRANT_ID>]
dispatch approvals rules [list [--workspace DIR] [--json]]
dispatch approvals rules add allow|ask|deny [--id ID] [--caller C] [--action A] [--effect E]
                    [--host H]... [--env E]... [--method M]... [--note T] [--ask-every-time] [--first]
dispatch approvals rules rm <ID>
dispatch approvals rules test <ACTION> [URL] [-X METHOD] [--env E] [--caller C] [--workspace DIR] [--inline]
dispatch mcp config [--client claude-code|codex|grok|cursor|vscode|claude-desktop|generic]
                    [--http [--addr A]] [--apply [--project] [--yes]]
dispatch skill install|uninstall [--harness claude-code|codex|grok]... [--project] [--agents-md] [--force] [--yes]
dispatch skill show                          # the SKILL.md (frontmatter + agents-guide.txt)
dispatch import curl [COMMAND | -- WORDS... | -] [--folder F] [--name N]   # request.from_curl; stdin if no COMMAND
dispatch import har FILE|- [--folder F] [--host H]... [--method M]... [--content-type T]...
                    [--include-static] [--keep-duplicates] [--limit N]       # import.har (the CLI reads FILE)
dispatch import http FILE|- [--folder F]                                     # import.http (the CLI reads FILE)
#   all: [--credentials variable|drop|keep] [--secret-env ENV] [--dry-run] [--json] [--workspace DIR]
#   errors: an `error:` line (the ActionError JSON with --json); --secret-env without a writable store: exit 2
#   (`import curl --dry-run` is import.curl: nothing is saved)
dispatch secret set NAME [--env E] [--description D] | list [--env E] [--json] | rm NAME [--env E] [--undeclare]
dispatch export curl <ID> [--resolve [--env E] [--var k=v]... [--reveal-secrets]] [--json]   # request.to_curl
dispatch export http [ID... | --folder F] [-o FILE] [--json]                  # export.http (default: every request)
dispatch browser status [--json] | domains [--json]
dispatch browser cookies list [--json] | allow <DOMAIN> | revoke <DOMAIN> | sync [DOMAIN]
dispatch browser in-page allow|revoke <DOMAIN>    # also: impersonate|agents allow|revoke <DOMAIN>
dispatch browser consents [--json] | allow <ID> | deny <ID>   # the popup's consent changes waiting for you
dispatch browser capture start [--domain D]... [--max N] | stop | list [--limit N] [--domain D] [--json]
                         | save <ID> [--folder F] [--name N] [--workspace DIR] | clear
dispatch browser install [--browser chrome|chromium|brave|edge]... [--extension-id ID]... [--print]
dispatch browser uninstall [--browser B]...
# global: --socket PATH (env DISPATCHER_SOCKET), --daemon | --no-daemon, -v/--verbose
```

- **Agent-first surface.** An agent that has never seen dispatch should get
  it right by guessing from curl, httpie and gh, and recover by reading the
  error. So: curl's `-d/-H/-q/-i/-s/-m`, httpie's items, `--json` wherever
  output matters, stable exit codes, non-interactive by default (only
  `setup`, `agent` and `approvals watch` prompt, and only on a TTY), and
  errors that name the next command (clap suggestions for commands and
  flags, did-you-mean for request ids, hints for connection refused,
  missing variables, a stale daemon, no workspace).
- **Help.** `cli::command()` adds a hand-grouped top-level template
  (`cli::GROUPS`: Requests, Browser, Agents & MCP, Start here, Advanced; a
  unit test checks every visible command is listed) and the examples
  block. The global flags (`--socket`, `--daemon`, `--no-daemon`, `-v`) are
  `hide = true`, listed once under "Global options", and explained in
  `dispatch daemon --help`; `-V` works on every command but is listed only
  at the top. Each command has 1-3 examples in `after_help`. clap's `help`
  subcommand is replaced by `commands::help`, which renders
  `dispatch <path> --help` or a topic: `help agents` prints
  `src/agents-guide.txt`, which README.md embeds between
  `agents-guide:start/end` markers (a test keeps them identical).
- **One-off requests** (`commands/oneoff.rs`). The CLI builds an
  `InlineRequest` and calls `request.send { request, workspace?, env?, vars }`
  (§4): the same action, policy and transports as everything else, so an
  agent going through MCP can do exactly what the CLI does. URLs without a
  scheme get `http://` for localhost, `:PORT` (`localhost:PORT`), loopback,
  private and dotless hosts, `https://` otherwise; `{{...}}` URLs are kept.
  `-d` text that parses as a JSON object or array is a JSON body, `a=1&b=2`
  is form-encoded (curl's default), anything else text; an explicit
  `Content-Type` wins. Field items build a JSON object in the order given.
  JSON bodies are re-indented as text (`pretty_json`), never through
  `serde_json::Value`, which would sort keys and round big numbers; `--json`
  embeds the body as a `RawValue`. (Turning on serde_json's
  `preserve_order` instead would change key order in every crate the
  binary links, and with it `site/generated/`.) The workspace around the current directory (or
  `--workspace`) is used if there is one, so `{{vars}}`, `--env` and secrets
  work; outside one only `--var` interpolates. The body comes from
  `response.get` (text, 64 MiB cap; base64 for non-UTF-8 bodies, written raw
  when stdout isn't a terminal). Output: body on stdout (JSON
  pretty-printed unless `--raw`), `200 OK · 34 ms · 1.2 KB · type` on
  stderr; `-i` prefixes the status line and headers; `--json` prints
  `{ ok, status, reason, method, url, http_version, headers, body, json?,
  body_encoding, body_size, body_truncated, duration_ms, timing, redirects,
  response_id, saved?, exit_code }`, or `{ ok: false, error, hint?,
  exit_code }`. Exit codes as `run`: 1 at `--fail-on-status` (400) or a
  transport error, 2 for usage errors. `--save [ID]` (`folder/name`, else
  derived from the method and path) calls `request.from_inline` before
  sending, so the file gets `{{variables}}` for credentials and
  `{{base_url}}` for the host, never the literal values. When the request
  carries a literal credential and stdin and stderr are terminals, a dry
  run comes first and the user is asked (`[Y/n]`) whether to store the new
  values as secrets of the environment (`secret_env`); otherwise stderr
  says which were not stored and prints the `dispatch secret set` command.
  The request itself is sent as typed. A missing variable's hint names
  `dispatch secret set NAME` inside a workspace (and `run`'s does too). curl and shouting habits are accepted: `-X METHOD` (also
  `send -X PUT URL`), `-o FILE` (`-o json` is `--json`, as in `run`),
  upper-case verbs (`dispatch POST`) as hidden aliases; a URL where `send`
  wants the method, or an item where the URL goes, is a usage error that
  shows the right order.
- **Status screen** (`commands/status.rs`, bare `dispatch` or `status`).
  Connects to a daemon if one answers (never starts one), else an embedded
  host; reads `workspace.open`, `browser.status` (daemon only) and
  `agent.config` plus the credential resolver (source only, 2 s cap), and
  `secret.list` for the default environment (2 s cap): a `secrets` line
  with how many are declared and which have no value, and `dispatch secret
  set NAME` as the first suggestion when one is missing; always exits 0.
  Suggestions depend on the state (no workspace, empty, has requests,
  broken).
- **`ls`** prints `METHOD  id  name` in run order (path order, with
  folder.toml `order` first) from `workspace.open`'s tree.
  **`completions`** is `clap_complete` over `cli::command()`.
  **`open`** runs `$DISPATCHER_APP`, else `open -a Dispatcher --args DIR` on
  macOS, else a sibling `dispatcher-app`, detached. **`setup`** asks before
  each step and runs it through `dispatcher_cli::dispatch`: `init`,
  `browser install`, then for each coding harness found (`commands::harness::detect`:
  `claude`/`codex`/`grok` on `$PATH`, or `~/.claude`, `~/.codex`, `~/.grok`,
  `~/.cursor`) `mcp config --client <h> --apply` and `skill install --harness <h>`,
  and last `agent login`, which defaults to no: Dispatcher doesn't push its own
  agent, it serves the one you use. `--yes` runs only the harness steps
  (acceptance: each harness can call `request.send` over MCP and has the skill)
  and lists the others; without a TTY (or with `--print`) it only prints.
  Interactively it doesn't pass `--yes`, so each step shows its own diff and
  asks (setup reads one line per question and releases the stdin lock before
  the step reads its answer). Neither mode passes `--force`. It points at
  `approvals watch`, `--rex` inside Rex.
- **Harness setup** (`commands/harness.rs`, `edit.rs`, `mcp_config.rs`,
  `skill.rs`). Paths come only from `HOME`, `PATH`, `CLAUDE_CONFIG_DIR`,
  `CODEX_HOME`, `GROK_HOME` (tests use a temp HOME and fake binaries). Every
  write is a `Plan`: diffs (or the `claude` command line) on stdout, a
  `[y/N]` on a TTY, `--yes` otherwise; without a TTY and `--yes` nothing is
  written (exit 0, hint on stderr). A write is a `Transform` (current text →
  new text), not a fixed result: just before writing the file is re-read, and
  if it changed since the diff (Claude Code rewrites `~/.claude.json` often)
  the transform runs again on the fresh text, re-shown and re-asked on a TTY,
  so a concurrent edit is kept rather than reverted. A delete whose file
  changed is refused. JSON configs are edited as text, replacing
  or inserting only `<servers key>.dispatcher` at the top level, so
  `~/.claude.json` keeps its key order (and its `projects.<path>.mcpServers`)
  and JSONC keeps comments (serde_json's map is sorted; turning on
  `preserve_order` is ruled out above). An existing entry is read with its
  comments and trailing commas stripped and merged (its other keys, e.g.
  `env`, stay); one that still doesn't parse is refused. A BOM and CRLF line
  endings are kept. TOML goes through `toml_edit`, setting only our keys of
  `[mcp_servers.dispatcher]`, compared without formatting and keeping a
  replaced value's trailing comment. Writes (`edit::write_file`) go through a
  `tempfile::NamedTempFile` in the target's directory (exclusive, 0600), given
  the old file's mode (new files 0644, or 0600 when they hold the HTTP
  token), fsynced, then renamed. A symbolic link (stow, chezmoi, home-manager)
  is written through to its resolved target, and an unwritable target is an
  error that leaves the link alone; a file with several hard links is
  rewritten in place. Formats, from each harness's docs:
  Claude Code `claude mcp add --scope user|project` when the CLI is on `PATH`
  and the transport is stdio (remove first if a different `dispatcher` exists;
  if the add then fails, the error gives the `claude mcp add-json` command that
  restores the old entry). With `--http` the file is written directly, so the
  token never appears on a command line. Otherwise `~/.claude.json` /
  `.mcp.json` `mcpServers`; Codex `~/.codex/config.toml` / `.codex/config.toml`
  (`command`/`args`, or `url` + `http_headers`); Grok Build `~/.grok/config.toml`
  / `.grok/config.toml` (`url` + `headers`); Cursor `~/.cursor/mcp.json`; VS Code
  `.vscode/mcp.json` `servers` (project only); Claude Desktop its
  `claude_desktop_config.json` (stdio only). Skills: `SKILL.md` = `name`,
  `description` frontmatter + `agents-guide.txt`, in `~/.claude/skills/dispatch/`,
  `~/.agents/skills/dispatch/` (Codex) or `~/.grok/skills/dispatch/`, or the
  project's `.claude/`, `.agents/`, `.grok/` copies. The frontmatter carries
  a `# generated-by: dispatch skill install` YAML comment (every harness
  ignores comments); `install` replaces and `uninstall` removes only files
  with it (or exactly the first, unmarked version), anything else needs
  `--force`. `--agents-md` writes a
  `<!-- dispatch:start ... -->`/`<!-- dispatch:end -->` section into `AGENTS.md`
  (Codex: `~/.codex/AGENTS.md` or the project's; Grok: the project's).
  Markers count only as whole lines, and a start without an end, an end
  without a start, or more than one section is an error to fix by hand, so
  a stray marker can't take the user's text with it. The
  command is `skill`, not `agents`, to stay clear of `dispatch agent`.
- **`approvals watch --rex`.** With `$REX_SESSION` set and `rex` on `PATH`, it
  checks the daemon answers (else exit 3), runs `rex split -s $REX_SESSION
  [-b $REX_BLOCK] --split=right --label approvals --focus=false --shell=none --
  <dispatch> [--socket S] approvals watch` (`--shell=none`: the arguments stay
  argv, a socket path with spaces included) and returns 0; otherwise (or if
  `rex split` fails) it says why on stderr and watches in place. No
  `--keep-open`: the daemon check up front covers the usual failure, and a
  kept pane would linger after every Ctrl-C.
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
  the whole workspace; recursive, in path order, except that a folder.toml
  `order` puts its listed children first). Paths are resolved against
  the current directory first, then the workspace root; anything else is
  tried as an id or folder. Duplicates run once. An unknown target is a
  usage error listing up to five close matches (edit distance, same last
  segment, substring).
- **Sending.** Each request is one `request.send { workspace, id, env, vars }`
  (plus `response.get { body: "text", max_bytes: 65536 }` for `--show-body`).
  `--parallel N` runs up to N at once through `buffered(N)`, so results are
  printed in input order as soon as their predecessors are done. `--env` is
  checked against the workspace's environments up front.
- **`run --watch`** (`commands/run.rs`, `watch`). It needs the daemon,
  because only the daemon watches files (§2b): it opens the backend with
  `BackendMode::Daemon` (`connect_or_start`, so the daemon is started if
  needed, even with `$CI` set); `--no-daemon` is a usage error. Rather than
  watching files itself, the CLI subscribes to the daemon's events before
  the first run, then re-runs after `RequestChanged` or `WorkspaceChanged`
  for its workspace (or a `Lagged` gap). That also catches edits made
  through actions (the app, an agent). Changes are debounced: the re-run
  starts 200 ms after the last one. Each run reopens the workspace and
  re-resolves the targets, so a new file in a watched folder is picked up;
  an error in a run (unknown target, bad file) is printed and the watch goes
  on. Runs are separated by a `── changed: <ids or paths> ──` line on
  stdout; the status line goes to stderr. `--output json` is a usage error
  (one document per run isn't a useful stream). Ctrl-C, even mid-run, exits
  with the last finished run's exit code (130 only if none finished), so a
  script can tell how the final state looked; if the daemon goes away, it
  exits 1.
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
    without `--daemon`/`--no-daemon`, `approvals`), or a coding agent's call
    needed the user's approval and nobody could answer (§8b, "Agent-driven
    CLI calls"). Wins over `1` and `2`.
  - `130`: cancelled with Ctrl-C (`agent`, `approvals watch`). `run --watch`
    exits with its last run's code instead.
  - The codes and the action-error mapping (`code_for`), `Exit` and the
    user-only refusal are the kernel's (`windlass_cli`), shared by every
    Windlass CLI.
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
- **`init`** calls `workspace.create` through the usual backend. An existing
  workspace is exit 2 (checked before connecting, and `conflict` from the
  action). `--example` creates the demo workspace instead (default directory
  `./dispatcher-demo`):
  - The files of `examples/demo-workspace/` are embedded with `include_str!`
    in `dispatcher_host::example` (`DEMO_FILES`), parsed with the core model
    types and replayed as `workspace.create` (manifest vars, environments
    `demo` and `local`) then `request.create` + `request.update` per request.
    Nothing is copied as bytes, so the example is held to the form the
    actions write: `crates/dispatcher-host/tests/example.rs` checks that
    `DEMO_FILES` lists exactly the directory's files and that creating it
    reproduces every file byte for byte (apart from the new manifest id).
    Variables come back sorted, since JSON objects over the wire are.
  - There is no response-to-variable chaining yet, so the demo API's bearer
    token and session cookie are deterministic and stored as plain `token`
    and `session` variables; the `auth/log-in` request shows where they come
    from. They are public demo values, not secrets.
  - The host module takes any `Backend`, so the app offers the same
    workspace: its empty state (no workspace open) has an "Open Sample
    Workspace" button that creates `~/dispatcher-demo` through
    `Api::create_demo_workspace` (or opens it if it exists).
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
  Prompts for a request print the policy's one-line prompt (method, URL,
  environment, workspace, rule); others print the caller, action and input
  plus the rule that asked. `rules` (`commands/approval_rules.rs`) wraps the
  `policy.*` actions and, unlike the rest, uses the default backend
  selection (embedded without a daemon: rules are files). `list` and `test`
  open the workspace around the current directory (or `--workspace`) so its
  rules and variables apply; `test` passes the action's side effect from
  its spec and prints the decision, the request as the policy sees it, what
  "Allow for session" would cover, and every rule checked with why it
  didn't match.

- **`dispatch browser`** (`commands/browser.rs`, `browser_capture.rs`,
  `browser_host.rs`, M3; §8c). The action subcommands use the default
  backend selection: through a running daemon, consent changes reach the
  extension at once; embedded, they only edit `browser.toml`, and capture
  and cookie sync fail with "not connected" plus a hint to start the
  daemon. `install` writes the wrapper script and host manifests (and adds
  `--extension-id`s to `browser.toml`'s trusted ids), then prints the next
  steps; `--print` shows the files instead. `native-host` (hidden) is what
  Chrome runs: it takes the origin from its arguments (exit 2 without
  one), logs to stderr only, relays until Chrome closes stdin, and starts
  the daemon with `spawn_daemon` when the popup asks. `capture list` prints
  one line per capture (id, status, method, host and path, the query
  elided as `?…`) cut to the terminal's width on a TTY (`terminal_size`,
  then `$COLUMNS`); `--json` keeps full URLs, headers and bodies.
  `capture save` prints the output's `warnings` on stderr. `capture
  groups` prints the deduplicated endpoints (`browser.capture.groups`,
  numbered, with counts and statuses, then the noise left out).
  `capture save` without a capture id saves groups through
  `browser.capture.import`: `--all`, `--match GLOB`, or a numbered picker
  (`1,3-5`, Enter for all, `q` to cancel) on a terminal, the default when
  stdin and stdout are TTYs and `--json` isn't given; otherwise it is a
  usage error (exit 2) naming the choices. `--env`, `--cookies
  auto|browser|none`, `--site`, `--include-noise`, `--dry-run` and
  `--json` pass through.
  `consents` lists the popup's consent changes from `browser.status`
  (pending ones with their countdown, then recently denied, expired or
  failed ones); `allow <id>` / `deny <id>` answer them through
  `approval.respond`, so a coding agent running it is refused like
  `dispatch approvals` (`approval.*` is the user's). `status` adds a
  `consents` line while some wait.

## 8b. Agents, approvals and MCP (M2)

### Approvals

An agent or MCP client must never perform a write or external action that the
user didn't allow.

- **Policy.** `InteractivePolicy` replaces `DefaultPolicy` in the host.
  - `Ui` and `Cli` callers are allowed.
  - `Agent`, `Mcp` and `AgentCli` (a coding agent running `dispatch`,
    "Agent-driven CLI calls" below) callers:
    - `read` actions are allowed;
    - `write` and `external` actions are **ask**;
    - `approval.*` actions are **always denied**, so no agent can approve itself;
    - `secret.*` writes (`secret.set`, `secret.delete`) are **always denied**, so no agent can plant or replace a stored credential (`secret.list`, a read, is allowed).
  - Rules in the user's and the workspace's policy files decide by caller,
    action, host, environment and method ("Policy file" below); by default
    requests to local and private hosts and in `local`/`dev`/`test`
    environments are allowed.
- **`ApprovalBroker` service in core.** On `Ask`, the registry:
  1. parks the invocation;
  2. emits `Event::ApprovalRequested { approval_id, caller, action, summary, input (redacted) }`;
  3. waits for a decision.

  The decision comes from the `approval.respond` action: `allow_once`, `allow_session` (remembered for that caller and action until the daemon restarts; for a request only for its host, environment and method class, see "Policy file") or `deny`. Pending approvals time out as denied, after 10 minutes by default, or after 5 seconds when nobody can answer. `approval.list` shows what is waiting.
- **Who can answer.** Any UI window, or `dispatch approvals`, can respond. Embedded mode with no UI denies at once with a message pointing to the app or the daemon. The app's own embedded fallback is `Interactive`, since its cards answer (§7).
- **Audit.** The daemon installs a JSONL audit sink at `<state dir>/dispatcher/audit.jsonl`. It records every `Agent`, `Mcp` and `AgentCli` invocation and every approval decision, with secret-redacted inputs. Since W2-B a line also has `effect` (the call's effective side effect) and `invocation_id` (shared with the call's approval and events).

#### Implementation (M2)

- **Broker.** `action::ApprovalBroker` lives in core and is installed as a registry
  service (`RegistryBuilder::approvals`). The policy still only returns
  `Ask(prompt)`; the registry hands the `Ask` to the broker when one is
  installed, otherwise it keeps returning `approval_required`, so embedded and
  headless use never blocks. The broker:
  1. allows at once if a session grant exists for (caller, action id), or
     for (caller, action id, scope) when the policy answered
     `AskScoped` (M4, §8d);
  2. in `NoResponder` mode, denies at once ("approve it in the Dispatcher app or
     with `dispatch approvals` (both require the daemon)");
  3. otherwise stores a `PendingApproval { approval_id, caller, action, summary,
     input (redacted), created_ms, expires_ms, invocation_id? }`, emits
     `ApprovalRequested` with the same fields, and waits for the first of: an answer, the
     invocation's cancellation (→ `cancelled`, entry removed) or the timeout
     (→ `denied`, "expired after 10 minutes without an answer" plus
     `APPROVAL_HINT`, which names `dispatch approvals watch`, so an agent can
     tell its user; an MCP `approval_required` error gets the same hint);
  4. emits `ApprovalResolved { approval_id, caller, action, decision, by,
     reason, invocation_id? }`. `decision` is `allow_once`, `allow_session`, `deny`, `expired`
     or `cancelled`; `by` is the responder's `Caller`, `null` for `expired`
     and `cancelled`.

  Core has no tokio runtime, so the timeout runs on a `Timer` trait; the host
  supplies tokio's timer (`ThreadTimer` is the fallback).

  `ask_patiently` (#78) is the same ask for a change only the user may
  make, raised by a module rather than the policy: it returns the
  `PendingApproval` at once with a `'static` future for the answer, never
  uses a session grant (callers pass `GrantScope::Never`), and waits the
  full timeout even when no responder is connected. Denials carry
  `details.outcome` (`deny` or `expired`) so the module can tell them
  apart. The browser bridge uses it for consent changes from the popup
  (§8c).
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
  - `InteractivePolicy` denies `secret.*` writes (`effect` write or
    external: `fixed:secrets`, `fixed:secrets-external`) to every agent
    caller before any rule (like `approval.*`), and the agent never offers it as a
    tool. The MCP server doesn't list it either.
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
  Imports carry credentials in free text the key rules can't see: for
  `import.curl` and `request.from_curl` the `command` is shown re-rendered
  with its credentials as `{{variables}}` (masked whole if it doesn't
  parse), and `import.har`'s `content` is masked whole.
  Approval inputs (`PendingApproval`, `ApprovalRequested`) and the audit
  file use `redact_action_input`.
- **Audit file.** `dispatcher_host::FileAudit`: `<state dir>` is
  `dirs::state_dir()`, else `dirs::data_local_dir()`. One JSON line per
  `Agent`/`Mcp` invocation and per `approval.respond` call (`{ ts, caller,
  action, input, outcome, duration_ms }`), written by a background thread,
  mode 0600. At 20 MiB the file is renamed to `audit.jsonl.1` (replacing the
  previous one). It is the kernel's `windlass_core::file_audit::FileAudit`
  configured by Dispatcher: the filter above, `redact_action_input` as the
  redactor, 20 MiB and one rotated file, path `DISPATCHER.audit_path()`.
  The kernel's defaults are 10 MB and three files (`.1` to `.3`); a product
  can also mask one action's input (`FileAuditBuilder::redact_action`, for
  SQL literals say). `audit::tests::lines_are_pinned` pins a line's bytes.

#### Policy file

Goal: approvals that only interrupt when it matters. An agent hitting
localhost, or reading from a dev environment, just works; touching staging
or production asks once, with a prompt that says exactly what, and "Allow
for session" covers only that host and environment.

**Where.** The user's rules: `$DISPATCHER_POLICY`, else
`<config dir>/dispatcher/policy.toml` (`dirs::config_dir()`, e.g.
`~/Library/Application Support/dispatcher/policy.toml` on macOS,
`~/.config/dispatcher/policy.toml` on Linux). A workspace may add
`dispatcher.policy.toml` at its root (same format, `[[rule]]` only): meant
to be committed and shared with the team, and only able to make decisions
stricter. Both are re-read
when they change (an mtime and size check per evaluation), so edits apply
without restarting the daemon; `[approvals]` timeouts apply when the host is
built. A user file that doesn't parse is logged and its last good rules
(none at first) keep applying, with the error shown by `rules list` and
Settings; a workspace file that doesn't parse becomes one rule asking for
everything (`workspace:invalid-file`), since it meant to tighten something.

```toml
[approvals]
timeout = "10m"               # how long a prompt waits for an answer (default 10m)
no_responder_timeout = "5s"   # ... when no app window or `approvals watch` is connected (default 5s)

# Checked top to bottom; the first rule whose conditions all match decides.
# Every condition is optional; a missing one matches anything.

[[rule]]
id = "prod-writes"            # optional; shown in prompts, used by `rules rm` (default rule-<n>)
note = "production: always confirm"   # optional; shown in prompts
env = ["prod", "production"]  # environment names, `*` wildcards, case-insensitive
method = "write"              # HTTP methods, or read (GET/HEAD/OPTIONS) / write (the rest)
decision = "ask"              # allow | ask | deny
allow_session = false         # ask: no "Allow for session" (default true)

[[rule]]
id = "staging-reads"
host = "*.staging.example.com"   # name, *.suffix, IP, CIDR, loopback, private or *
method = "read"
decision = "allow"

[[rule]]
caller = "mcp:untrusted"      # any-agent | agent[:<session>] | mcp[:<client>] | agent-cli[:<harness>] | * (default)
action = "request.*"          # action id or prefix ending in `*` (default *)
effect = "external"           # read | write | external (optional)
decision = "deny"
```

**Precedence: first match wins**, in this order (chosen over
most-specific-wins because the order is visible in the file and in
`rules list`, and `rules test` can show each step):

1. **Fixed** (`fixed:*`): `approval.*`, `secret.*` writes, `policy.add` and
   `policy.remove` are denied to agents and MCP clients. No file can change
   this. `Ui` and `Cli` callers are always allowed (`fixed:your-clients`);
   a coding agent running `dispatch` is an `AgentCli` caller, not `Cli`
   ("Agent-driven CLI calls" below).
2. **User** (`user:<id>`): `policy.toml`, top to bottom.
3. **Built-in** (`builtin:*`), the defaults for a developer at a company:
   `loopback` allows `request.send` with any method to `localhost`,
   `*.localhost`, `127/8` and `::1`; `local-network-reads` allows reads
   (GET, HEAD, OPTIONS) from `private` addresses (RFC 1918, link-local,
   ULA `fc00::/7`), `*.local` and `*.test`; `dev-environment-reads` allows
   reads in environments named `local`, `dev` or `test` (from hosts the
   environment defines, below); `reads` allows `read` actions; `ask` asks
   for everything else. Writes to a VPN or corporate network (`10.x`,
   `corp.local`) ask: they are often shared.
4. **Workspace** (`workspace:<id>`): the workspace's
   `dispatcher.policy.toml`, evaluated on its own (first match wins
   *within the file*) and the stricter of the two results wins (`deny` >
   `ask` > `allow`), so a workspace can only tighten; its `allow` rules
   have no effect (listed as such). When both ask, a workspace rule with
   `allow_session = false` decides, so "Allow for session" isn't offered.
   It applies to saved requests of the workspace and to inline sends that
   name it (`workspace`).

`caller` conditions are labels, not authentication: an MCP client declares
its own name (`mcp:<name>` is self-chosen), and anything that can run a
shell as the user can call itself anything; a coding agent can also speak
MCP over stdio to `dispatch mcp` and become `mcp:<any name>` instead of
`agent-cli:<harness>`. `any-agent` (the same as `*`) matches the built-in
agent, MCP clients and agent-driven CLI calls alike: rules that must hold
for agents should use it, not one kind or name. Use them to organize rules, not to trust one client over
another. Likewise, the fixed `policy.add`/`policy.remove` denial stops
agents going through MCP, the built-in agent and agent-driven CLI calls
that are detected; an agent with a shell that hides itself (below) can
still run `dispatch approvals rules add` as the user, or edit the file.

**Matching a request.** `request.send` is resolved before it is decided
(`policy::resolve_send`, no secret is read and the keychain is never
asked). It first re-reads what the send will re-read (the manifest, the
environment, `local.toml`, the saved request), then takes the request plus
`overrides`, the environment (`env`, else the default), and the variable
layers the send itself uses, in the same order (invocation `vars`, the
`run`'s captured values from the `CaptureStore`, `local.toml`, environment
and workspace `[vars]`). The policy and `Scope::resolve` look names up
through one function, `VarLayers::candidates`, so they can't disagree on
which layer a name comes from (they did: the policy once ignored run vars,
so a capture shadowing `base_url` was sent to its own host while an
environment rule vouched for the environment's). Declared secrets, secret
captures, `{{$dynamic}}` values and undefined variables stay `{{name}}`.

- **The host is the one the HTTP client contacts**: `url::Url::parse` of
  the rendered URL, as `prepare` parses it (WHATWG: `\` is a path
  separator, `http://evil.com\@localhost/` is `evil.com`; IDNA; `0x7f.1` is
  `127.0.0.1`). A scanner following the same authority rules finds which
  bytes are the scheme, authority and host, and must agree with `url`. If
  they disagree, the URL has whitespace or control characters, the scheme
  isn't http(s), or a secret or undefined variable is in the authority, the
  host is unknown: only rules without host conditions match (so it asks).
  Hostnames are never resolved, so `private` matches IP literals only.
- **Origins.** Each rendered byte remembers where it came from: the
  environment's own `[vars]`, the workspace's other files (request
  literals, `local.toml`, workspace `[vars]`), the caller (inline URL,
  `vars`, `overrides.url`, and **run vars**: captures come from responses,
  which an agent may control, e.g. from a local server it runs) or unknown
  (a secret capture is unknown *and* the caller's). `host_from_caller` is
  set when any
  scheme or authority byte is the caller's, even if the host is unknown.
  **An environment `allow` rule matches only when the host is known and
  every byte of it came from that environment's `[vars]`**
  (`host_from_environment`, e.g. its `base_url`), so `env = "dev"` doesn't
  allow an agent's inline `https://api.example.com`, a `{{secret}}.evil.com`
  host, a request file's literal URL, or a captured `{{base_url}}` (a
  host rule still matches its parsed host). A capture used only in the
  path, query, headers or body leaves the host the environment's.
  `ask` and `deny` env rules match
  regardless (tightening is always safe). Other actions have no request:
  rules with `host`, `env` or `method` don't match them.
- **Checked again at send time.** What the policy found out reaches the
  handler as a `TargetCheck` (`Resolved(RequestTarget)`, `Unresolved` for a
  send whose request couldn't be worked out, or `NotApplicable`;
  `ActionContext::policy_check`). `InteractivePolicy` brings a resolver for
  `request.send` (`ApprovalPolicy::resolvers`; it calls
  `PolicyService::resolve_target`, which re-reads the workspace files) and
  decides in `ApprovalPolicy::decide`; its `check_with_target` resolves and
  decides in one synchronous call, with the same result. Wrapping policies
  (`BrowserPolicy`, the host's `SharedPolicy`) forward `decide`,
  `check_with_target` and `resolvers`. For agents and MCP clients, `request.send`
  resolves the target again from the files it actually reloaded and
  refuses (`denied`, "changed after it was checked") when it differs from
  the checked one, or nothing was resolved, and it isn't allowed on its own
  (a rule or a session grant): a file edited or written while an approval
  waited can't swap the request. The target carries how the browser
  session is used (`mode`: `impersonated`/`in_page`, `cookies`:
  `browser`); rules and grants don't look at those, so a change there is
  refused even when the new target would be allowed on its own (an "Allow
  for session" answer doesn't cover a request that started sending the
  user's cookies while it waited). An unresolved send's prompt is never
  grantable.
- **Redirects.** For agents and MCP clients, `request.send` sets
  `PreparedRequest::redirect_guard`: before following a redirect to another
  host, the engine asks the policy about that hop (as a caller-chosen host:
  environments don't vouch for it); unless it would be allowed (a rule or a
  session grant), the redirect isn't followed and the 3xx is returned. On
  any cross-origin hop, besides `Authorization` and cookies, every header
  whose value contains a secret of the request is dropped, and a 307/308
  whose body contains one isn't followed (for every caller: the 3xx is
  returned). In-page sends can't be checked per hop (the browser follows
  redirects), so a guarded one asks the page not to follow any (`redirect:
  "manual"`: an opaque redirect, status 0).

**Prompts.** An `ask` becomes `Decision::AskWith(AskRequest { prompt, scope,
context })`. The prompt is one line, the same in the app, `dispatch
approvals`, the agent REPL and the error an MCP client gets, and leads with
the parsed host: `MCP client "claude-code" wants to send a request to
api.example.com: POST /v2/users?token={{token}} (environment prod,
workspace "Shop API"). Asked by builtin:ask: no rule allows it.` (an
unknown host reads "a host not known before sending" with the whole URL).
The URL has plain variables resolved, secrets as `{{name}}`, user info
dropped, credential-like query values (`is_sensitive_key`, `key`, `apikey`,
`sig`, ...) as `••••`. Everything a caller or a file controls (client
names, URLs, environment and workspace names, rule notes) has control and
bidirectional characters, line and paragraph separators, zero-width
characters, word joiner, BOM and soft hyphen escaped (`policy::sanitize`,
also applied to session grant keys) and is cut (the URL
at 300 characters). `request.create` and `request.update` prompts say what
they set (`save POST https://…`, `set the URL to …`), `workspace.create`
its path, vars (credential-like values masked), environments and declared
secrets. `context` (`ApprovalContext { rule, reason, request:
RequestTarget { method, url, path, host, environment, workspace,
workspace_id, host_from_caller, host_from_environment, mode, cookies } }`) rides along in
`PendingApproval` and `ApprovalRequested`.

**Scoped grants.** For a request, "Allow for session" stores the grant key
`<read|write> requests to <host> in <env> (workspace <id>)` (or `(no
environment)`, and no workspace part outside one): the same caller may then
send requests of that method class to that host in that environment of
that workspace, nothing else. `request.create`/`request.update` grants are
never action-wide (a saved URL is sent later): `<action> with URLs on
<host> (workspace <id>)` for a literal URL, `<action> without URL or method
changes (workspace <id>)`, and a
templated URL always asks. `workspace.create` always asks. Other actions
keep the per-action grant; `allow_session = false` makes an ask
non-grantable.

**No responder.** The daemon gives the broker a `ResponderProbe`: a UI or
CLI connection subscribed to `approval_requested` events (an app window,
`dispatch approvals watch`, `dispatch agent`) counts as a responder
(`ServerStats::approval_responders`). With none, a prompt waits only
`no_responder_timeout` (5 s) and is then denied with the prompt and "Ask
the user to open the Dispatcher app or run `dispatch approvals watch`"
(`details.no_responder`). It never suggests a rule: the caller is the
agent, and loosening the policy is the user's call (`rules test` shows the
user a `rules add` command, `policy::suggest_rule`, without `--caller`); if a responder
connects during the short wait, the prompt gets the rest of the normal
timeout. Without a probe (embedded hosts, the app's embedded fallback) the
broker assumes someone can answer.

**Core API**: `policy::PolicyService`
(a registry service, shared with `InteractivePolicy` and the `policy.*`
actions) wraps the kernel's `windlass_core::policy::PolicyEngine<PolicyRule>`
(§15, W2-B) with Dispatcher's resolution. It has `evaluate(&Subject { caller,
action, effect, target: Option<&RequestTarget> }, workspace_root) ->
Evaluation { decision, rule, source, reason, allow_session }`, `explain` (the
same plus every rule checked, with why each didn't match),
`resolve_target(caller, spec, input)` (the `request.send` resolver),
`evaluate_call(caller, spec, input, request)` (with the workspace's rules),
`check(caller, spec, input)` (both) and `add_rule`/`remove_rule`
(`toml_edit`, comments kept, the whole file validated before writing).
`PolicyRule` is Dispatcher's rule format (it implements the kernel's
`Rule`): `host`, `env` and `method` are its conditions, checked in that
order of method, host, env after the kernel's caller, action and effect.

**Actions** (core, `actions/policy.rs`):
- `policy.rules` (read) `{ workspace? }` → `{ path, error?, workspace_path?,
  workspace_error?, timeout_secs, no_responder_timeout_secs, rules: [{ rule,
  source, id, decision, when, definition, effective }] }` in evaluation
  order.
- `policy.add` (write) `{ rule, first? }` → `{ rule, path }`; without an
  `id` one is made up (`allow-api-example-com`, then `-2`, ...).
- `policy.remove` (write) `{ id }` → `{ rule, path }`.
- `policy.test` (read) `{ action?, effect?, caller?, url?, method?, env?,
  workspace?, inline? }` → `{ decision, rule, reason, allow_session,
  request?, grant_scope?, trace: [{ rule, decision, matched, why_not }] }`.
  Agents may read and test the rules (it explains their denials); only the
  user may change them.

#### Agent-driven CLI calls

Goal: one policy whether a coding agent uses Dispatcher over MCP or runs
`dispatch get …` through its shell tool. Before this, approvals only gated
MCP, and the agents guide told agents to use the CLI.

**Detection** (`dispatcher_cli::agent_caller` over the kernel's
`windlass_cli::AgentDetector`, once per process, from the environment the
harness sets in the shells it spawns; checked December 2026). The
harnesses' variables are the kernel's (`windlass_cli::agent::HARNESS_VARS`);
the product adds `<PREFIX>_CALLER` from its identity:

| Variable | Harness id |
|---|---|
| `DISPATCHER_CALLER=agent` or `agent:<name>` | `agent`, or `<name>` normalized |
| `CLAUDECODE` (set to `1` by Claude Code's Bash tool) | `claude-code` |
| `CODEX_SANDBOX`, `CODEX_SANDBOX_NETWORK_DISABLED`, `CODEX_THREAD_ID` (Codex CLI) | `codex` |
| `CURSOR_AGENT`, or `CURSOR_EXTENSION_HOST_ROLE=agent-exec` (Cursor agent terminals, `cursor-agent`) | `cursor` |
| `GEMINI_CLI` | `gemini-cli` |
| `AI_AGENT=<name>` (generic; Claude Code sets `claude-code_<version>_agent`) | first `_`-segment |
| `AGENT=<name>`, known names only (`amp`, `goose`, ...) | `<name>` |

Grok Build documents no variable of its own (its `GROK_*` variables are
settings the user sets, not markers): it is recognized through `AI_AGENT`
or by starting it with `DISPATCHER_CALLER=agent:grok`. There is no
parent-process check: it would cost a process listing on every call, and a
terminal started from a harness (or `cargo test` run by one) would be taken
for the agent. `DISPATCHER_CALLER` has no `user` value and there is no
`--as-user` flag, so nothing an agent reads in `--help` offers a way out.

**`Caller::AgentCli { harness }`**, a new variant rather than `Agent` or
`Mcp`: `Agent { session }` is the built-in agent (its REPL answers its own
session's approvals, and transcripts key on the session); `Mcp { client }`
would make rules for MCP clients silently cover shell use. A separate kind
lets rules say `caller = "agent-cli"` or `"agent-cli:codex"`, labels say
"Claude Code (via the CLI)", and grants (keyed by caller) cover one
harness's CLI calls for the daemon's lifetime (every `dispatch` process is
a new connection, so a per-process caller would make "Allow for session"
useless). `Caller::acts_for_user()` (`Ui`, `Cli`) / `is_agent()` replace
the `Agent | Mcp` matches, so a new variant defaults to "not the user".

**Wiring.** The CLI connects with `ClientKind::AgentCli` and the harness as
its name (`cli_client_info`); daemons that predate it refuse the handshake
(unknown kind), so an agent's call never silently runs as the user's (Auto
mode then runs embedded, where an ask fails fast). In-process,
`commands::caller()` returns `AgentCli`. Every backend is wrapped in
`AgentCliBackend`, which also forces the invocation's caller, so
policy, prompts, audit and grants see the agent on both paths. An
`AgentCli` connection subscribed to events is not a responder. `$CI` no
longer forces embedded mode for an agent (Cursor's agent terminals set
`CI=1`): its calls prefer the user's daemon, where approvals can be
answered.

**Waiting and failing.** On a daemon, `AgentCliBackend` subscribes to events
before each invocation (and before `spawn_job`, for as long as the process
follows the job; `job`/`jobs` rewrite an unanswerable job failure the same
way) and prints one line on stderr per approval its call
raises: `waiting for the user's approval in Dispatcher or \`dispatch
approvals watch\` (asked by <rule>: <reason>)`. A "nobody can answer"
denial (`details.no_responder` from the daemon after
`no_responder_timeout`, or `NO_RESPONDER_MESSAGE` from an embedded host,
which denies at once) is rewritten to the prompt plus what to ask the user
(open the app, or `dispatch daemon start` and `dispatch approvals watch`),
and the command exits **3**, even when it printed the failure itself (`run`
reports per request). A user's denial stays exit 1.

**User-only commands** refuse to run (exit 1, before any work) for an
agent caller, telling it to ask the user to run them in their own
terminal: `secret set|rm`, `approvals allow|deny|watch|revoke`, `approvals
rules add|rm`, `skill install|uninstall`, `mcp config --apply`, `mcp add`,
`browser … allow`, `browser install|uninstall`, `agent login|logout`,
`daemon stop|restart`, `open DIR` (the app would open, and remember as
known, a workspace the agent picked; `dispatch open` without a path opens
the app's last workspace, not the one around the agent's directory), and
`setup` (without `--print`). `jobs cancel` works only on jobs the same
harness started (`AgentCliBackend::cancel_job` compares `Job::caller`).
Reading (`secret list`, `approvals rules list|test`) goes through the
policy like any call.

`dispatch browser native-host` still runs for an agent caller (Chrome
started from an agent's shell inherits its variables, and refusing would
only break capture there), but sends `agent_env: true` in `native_hello`,
so the bridge refuses popup actions through it (§8c, "Consent").

**Opening a copy from the app.** For `Ui` callers, `workspace.open` of a
root whose `id` another known or open root owns (`workspace_open_check`'s
deny case) becomes a non-grantable ask, "Open this workspace anyway? …",
answered in the app's approval card before it opens or is remembered.

**Secrets from the agent's shell.** `ForwardSecretEnv` still sends the
shell's `DISPATCHER_SECRET_*` variables for agent callers. It is the
user's shell environment, inherited by the harness; an agent that sets one
only supplies a value it already knows (it can't read one it doesn't), and
Dispatcher still masks it in outputs, logs and audit. Values in the
keychain never come back out.

**Honesty.** Detection is best effort: an agent can `unset CLAUDECODE` or
call the binary through a wrapper. The boundary that holds is the harness's
own permission system (which asks before a shell command) plus Dispatcher
keeping secret values out of everything it returns. A user wrongly taken
for an agent (a terminal opened from inside a harness) runs the command
from a fresh terminal.

### Built-in agent (`dispatcher-agent`)

> **Parked (§14).** Hidden by default since #59: the app shows it only with
> Settings → Advanced → "Show built-in agent", and `dispatch agent` is
> hidden from the top-level help (it still works).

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
  - `agent.credential_status` (read) `{check_ant?}` → `{provider, providers: [{provider, model, configured, source: keychain|environment|ant_cli|none, verified, env_var, secret: {workspace_id, environment, name}, ready}]}`: where each provider's credential would come from in the process running the agent, in the resolver's order but presence only: `SecretStore::contains` (the keychain store finds the item without reading its password), the env var's presence, and `ant` on PATH. `ant auth print-credentials` runs only with `check_ant` (`verified: true`). Never a value; `secret` is the `secret.set` location for a key.
- **Events.** `AgentDelta {session, text}`, `AgentThinking {session, text}`, `AgentToolCall {session, call_id, action, input}` (redacted), `AgentToolResult {session, call_id, ok, summary}` and `AgentFinished {session, stop_reason}` (also emitted when the job is cancelled).

### MCP (`windlass-mcp`, rmcp 3.x; Dispatcher's preset in `dispatcher-mcp`)

- **Server.** It exposes `Backend::specs()` as MCP tools: read actions are annotated read-only, write actions as non-destructive edits (`*.delete` destructive), external ones open-world. Each MCP client is `Caller::Mcp { client }`.
  - Transports:
    - stdio: `dispatch mcp`, a proxy to the daemon that auto-starts it
    - streamable HTTP: served by the daemon on 127.0.0.1, with a bearer token stored in a 0600 file
  - `dispatch mcp config` prints client config snippets.
  - As built (M2) — see "MCP server as built" below.
- **Client.** External MCP servers are configured in the user config. Their tools are registered as dynamic actions `mcp.<server>.<tool>` with side effect `external`, so they always go through approval. The built-in agent can use them like any other action.
  - As built (M2) — see "MCP client as built" below.

### MCP server as built (M2)

`windlass-mcp` depends on `windlass-core` and `windlass-protocol` only;
`dispatcher-mcp` is Dispatcher's preset on it. rmcp 3.13 with
`default-features = false` (no `chrono`, which has an advisory); features
`server`, `macros`, `base64`, `transport-io`, plus
`transport-streamable-http-server` in this crate. rmcp speaks MCP up to
`2025-11-25` with `initialize`, and `2026-07-28` (no handshake; client info in
each request's `_meta`). We read the client name with
`RequestContext::client_info()`, which covers both.

- **Per product.** The server, the HTTP endpoint and the client hard-code no
  product values: the product passes an `McpProduct`
  (`windlass_mcp::product`) with its `AppIdentity` (`serverInfo`/`clientInfo`
  name, version and title; where `mcp.toml` lives: `$<PREFIX>_MCP_CONFIG`,
  else `<config dir>/<config_dir>/mcp.toml`; the keychain service and
  variable prefix named in missing-secret errors), the server
  `instructions`, its `ToolCatalog` (named groups with member ids and id
  prefixes, a fallback group, the default groups, hidden actions, hidden
  arguments and shape-by-reference arguments) and the approval hint added
  to `approval_required` tool errors. `HiddenActions::default()` hides the
  kernel's `approval.*` and `secret.*`; a product adds its own. The server
  types are generic over the backend's event type (`McpServer<E>`); the
  client over the registry's product. Dispatcher's preset is
  `dispatcher_mcp::dispatcher` (`product()`, the `ToolGroup`/`ToolGroups`
  types `--tools` parses, `default_config_path()`, `HTTP_ADDR`), the values
  below, in the thin `dispatcher-mcp` crate, which also aliases the server
  types to Dispatcher's `Event`. The preset stays a crate of its own rather
  than moving into host or cli: host (MCP client options), cli (`dispatch
  mcp`) and daemon (the HTTP endpoint) all need it, and Dispatcher's MCP
  tests (they need Dispatcher's host) live next to it. Snapshot tests
  (`dispatcher-mcp/tests/snapshot.rs`, `tests/snapshots/tools-all.json`)
  pin what `dispatch mcp` offers.
- **`McpServer`** implements rmcp's `ServerHandler` by hand
  (dynamic tools, no macros). One value per stdio connection or HTTP session.
  - **Tool names are action ids, unchanged** (`request.send`). The MCP tool
    name rules (SEP-986, rmcp's `tool_name_validation`) allow
    `A-Z a-z 0-9 _ - .`, 1–128 chars. `tools::tool_name`/`action_id` are the
    identity, kept as the one place to change it. (The built-in agent maps
    `.` → `_` because the Messages API forbids dots; MCP doesn't.)
  - **Tools** come from `Backend::specs()` on every `tools/list`, filtered by
    the server's tool groups (see "Slim tool list"). Description: the first
    sentence of the action's description, plus "Needs the user's approval."
    for writes and sends. `inputSchema` is the compacted input schema; no
    `outputSchema`. Annotations: read → `readOnlyHint`; write →
    `destructiveHint: false` except `*.delete`; external → `openWorldHint`.
  - **Calls** run as `Caller::Mcp { client: clientInfo.name }` (`unknown` if
    absent). Success: the output once, as compact JSON text, and no
    `structuredContent`. An `ActionError` (including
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
  - **Not offered:** `approval.*`, `agent.*`, `secret.*`, every `*.allow`
    consent action, `browser.host.install`/`uninstall`, `policy.add` and
    `policy.remove` (all denied to MCP
    callers by the policy, so listing them only costs context), and the MCP client
    tools `mcp.<server>.<tool>` unless
    `McpServer::expose_mcp_client_tools(true)` (default false: a
    client such as Claude Code connected to Dispatcher would otherwise see a
    proxy of servers it usually runs itself). `mcp.servers`, `mcp.reload`
    and `mcp.server_tools` are offered.
  - **Backends.** A `BackendProvider` gives the backend for a client name:
    `SharedBackend` (in-process; the server sets `Invocation.caller`) or
    `PerClientBackend` (one lazily opened connection per client name).
- **Slim tool list (#54).** Tool definitions cost the client's context on
  every turn: before this, `tools/list` was 48 tools and 178 KB (101 KB of
  it `outputSchema`). Now:
  - **Groups** (`dispatcher_mcp::dispatcher::ToolGroups`): `core` (default:
    `workspace.list`, `workspace.open`, `request.get`, `request.create`,
    `request.update`, `request.from_curl`, `request.send`, `response.get`),
    `extra` (every other action, including ones from modules that name no
    group, so nothing lands in `core` by accident), `browser` (`browser.*`),
    `mcp-servers` (`mcp.*`), or `all` (`policy.rules` and `policy.test`, which
    explain an approval, are in `extra`). `dispatch mcp --tools core,browser`;
    over HTTP, `?tools=...` on the endpoint URL (read from the request's
    `http::request::Parts`, per session); `dispatch mcp config --tools ...`
    writes either. A tool outside the groups is an unknown tool (`-32602`).
    There is no `request.list`: `workspace.open` returns the request tree.
    `request.from_curl` (saves, with credentials turned into variables) is
    core rather than `import.curl` (parse only): an agent can already send
    a parsed request inline.
  - **Compact definitions** (`tools::compact_schema`): no `$schema`,
    `title`, `format`, `examples`, `pattern`, `additionalProperties: false`,
    `minimum: 0` on integers; `[T, null]` → `T`; `anyOf [S, null]` → `S`;
    string-constant `oneOf` → `enum`; descriptions only down to the
    arguments' fields. The registry still validates against the full
    schema. `request.send`'s `overrides` lists only its description ("same
    shape as request.update's `patch`"), and `response.get`'s
    `reveal_secrets` (UI only) is left out. The workflow lives in the server
    `instructions` (`dispatcher_mcp::dispatcher::INSTRUCTIONS`).
  - **One call per request.** `request.send` returns headers and body
    inline (§4, "Inline response").
  - **One payload.** Clients differ in which result field reaches the model
    (Cursor reads only `content`; Claude Code and Codex prefer
    `structuredContent`), so a result is the output as compact JSON text
    once, without `structuredContent` (allowed when no `outputSchema` is
    declared).
  - **Budget.** `dispatcher-mcp/tests/server.rs` fails when the default
    `tools/list` exceeds 16 KiB (it is about 12.5 KB).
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
- **`dispatch mcp config [--client claude-code|codex|grok|cursor|vscode|claude-desktop|generic] [--http [--addr ADDR]] [--tools GROUPS] [--apply ...]`**
  prints the snippet on stdout and where to paste it on stderr (`--apply`
  writes it: §8, "Harness setup"). Codex and Grok Build get TOML
  `[mcp_servers.dispatcher]`, VS Code `{"servers": ...}` with `type`. stdio:
  `{ "mcpServers": { "dispatcher": { "command": <current exe>, "args": ["mcp"] } } }`;
  for Claude Code also `claude mcp add dispatcher -- <exe> mcp`. HTTP: URL
  plus the `Authorization` header from the token file; Claude Code gets
  `claude mcp add --transport http dispatcher <url> --header "Authorization: Bearer …"`.
  Claude Desktop's config file only launches stdio servers, so `--http`
  there points back to the stdio snippet.

### MCP client as built (M2)

`windlass_mcp::client` (rmcp features `client`,
`transport-child-process`, `transport-streamable-http-client-reqwest`),
generic over the registry's product (`register`, `bind` and `shutdown` take
any `Registry<P>`). The host installs it.

- **Config** `<config dir>/dispatcher/mcp.toml` (`$DISPATCHER_MCP_CONFIG`
  overrides the path; both come from the product's `AppIdentity`, and
  `McpClientOptions::new(&product)` also takes the `clientInfo` sent to
  every server from it):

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
- **Tests.** `windlass-mcp` has a `test-server` feature: an rmcp server
  (`test_server::TestServer`: `echo`, `add`, `fail`, `slow`, `env`,
  `toggle`, `crash`, plus odd names and schemas) and the
  `windlass-mcp-test-server` binary serving it on stdio. The crate's
  dev-dependency on itself turns the feature on for tests, so
  `CARGO_BIN_EXE_windlass-mcp-test-server` is set; normal builds skip the
  binary. HTTP tests serve the same handler in-process on `127.0.0.1:0`.
  The client tests (`windlass-mcp/tests/client.rs`) run on a bare kernel
  registry with a test product; Dispatcher's composition (its host, its
  secret naming, its `mcp.servers` schema text) is tested in
  `dispatcher-mcp`.

## 8c. Browser bridge (M3)

The Chrome extension (`extension/`, MV3) connects the user's browser to the
daemon. It does three things: **capture** the requests a page makes (to turn
them into workspace requests), **sync cookies** of domains the user allowed
into the keychain, and run **in-page requests** (`mode = "in_page"`): a
`fetch` inside a tab of the target site, with that tab's session.

### Transport: native messaging, relayed to a bridge socket

```
 Chrome ── extension service worker
             │ chrome.runtime.connectNative("rs.dispatche.dispatcher")
             ▼ stdio: u32 length (native byte order) + UTF-8 JSON
 `dispatch browser native-host`  (Chrome starts it; a relay, no state)
             │ newline-delimited JSON over a Unix socket
             ▼ <daemon socket>.browser.sock (`daemon.browser.sock`), 0600
 daemon: BrowserBridge service (dispatcher-browser) ── browser.* actions, InPage transport
```

- **Why native messaging.** It is the only channel Chrome offers to a local
  process that needs no open port, and Chrome itself enforces which
  extensions may start the host (`allowed_origins` in the host manifest).
  The alternatives were a WebSocket on `127.0.0.1` (any local page and any
  local process could connect; it needs a token the extension can't get
  without a pairing UI, and Chrome may block private network access) and
  CDP (`--remote-debugging-port`, which hands over the whole browser and
  needs Chrome restarted with a flag; it is M4's job, not a replacement).
- **Why a separate bridge socket, not the daemon's JSON-RPC socket.** The
  daemon has to *call into* the extension (in-page fetch, cookie reads,
  capture on/off), while the JSON-RPC protocol only has client → server
  requests and broadcast events. Events would leak in-page requests (with
  their secrets) to every subscriber, and invoking actions as the native
  host would make it a policy-checked caller. A private point-to-point
  socket keeps the wire protocol unchanged and the bridge self-contained.
- **The native host is a dumb relay.** `dispatch browser native-host`
  (launched by Chrome through a wrapper script, see "Install") reads
  native-messaging frames on stdin and writes them to the bridge socket as
  JSON lines, and the reverse. It never interprets `fetch` or cookie
  messages. It only:
  - sends its own `native_hello` first (origin from Chrome's argv, its
    version and pid), then relays;
  - drops any message to Chrome over 1 MiB (Chrome's limit for host →
    extension messages; it would disconnect the port) and answers the
    daemon with an error for that message's `id`;
  - tells the extension the bridge state: `{"type":"bridge","state":"connected"}`
    or `{"type":"bridge","state":"waiting","detail":"…"}` (daemon not running);
  - while waiting, retries the bridge socket every 2 s, so starting the
    daemon later connects without restarting Chrome;
  - on `{"type":"start_daemon"}` from the extension (the popup's button)
    starts the daemon like `dispatch daemon start`;
  - exits when Chrome closes stdin. Its logs go to stderr (Chrome discards
    them unless started with `--enable-logging`), never stdout.
- **The daemon serves the bridge.** `dispatcher_daemon::run` asks the
  host's `BrowserBridge` service to listen next to its own socket, in the
  same 0700 directory (mode 0600, removed on exit). Embedded hosts have the
  service and the actions but no listener, so `browser.status` says
  `connected: false` with a hint to start the daemon, and in-page sends fail
  with `transport` / `kind: connect`. A browser being connected does not
  keep an idle daemon alive; a running capture does (it counts as work).
- **Several peers.** Each Chrome profile with the extension runs its own
  native host, so the bridge keeps a list of peers. Configuration is pushed
  to all of them; capture and cookie messages are accepted from any;
  commands go to the newest peer first, and an in-page fetch moves on to
  the next peer when one answers `no_tab`.

### Message protocol (version 1)

Every message is one JSON object with a `type`. Requests from the daemon
carry an `id` (a string) and are answered by a `result` with the same `id`.
Unknown `type`s are ignored (additive changes don't bump the version).

| direction | type | fields |
|---|---|---|
| host → daemon | `native_hello` | `protocol`, `origin` (`chrome-extension://<id>/`), `native_host: {version, pid}` |
| ext → daemon | `hello` | `protocol`, `extension: {id, version, user_agent}` |
| daemon → ext | `welcome` | `protocol`, `daemon: {version}`, `config` (below) |
| daemon → ext | `config` | `domains: [{domain, cookies, in_page}]`, `capture: {active, domains, max_body_bytes}`, `consents?: [{id, kind, action, domain?, domains?, state, message?, created_ms, expires_ms}]` (absent when empty; "Confirming consent from the popup") |
| ext → daemon | `captured` | `requests: [{request_id, ts_ms, method, url, tab_url?, resource_type, request_headers: [{name,value}], request_body?, body_encoding?: "utf8"\|"base64", body_omitted?, status?, response_headers?, error?, duration_ms?}]` |
| ext → daemon | `cookies` | `domain`, `cookies: [{name, value, domain, path, secure, http_only, same_site, expires?}]` (pushed on change for allowed domains) |
| daemon → ext | `fetch` | `id`, `url`, `method`, `headers`, `body_base64?`, `timeout_ms?`, `redirect: "follow"\|"manual"` |
| daemon → ext | `cookies.get` | `id`, `domain` |
| ext → daemon | `result` | `id`, `ok`, `result?`, `error?: {code, message}` |
| ext → daemon | `action` | `id`, `action`, `input`: the popup runs one of `browser.cookies.allow/revoke`, `browser.in_page.allow/revoke`, `browser.capture.start/stop`, `browser.capture.groups`, `browser.capture.import`; answered with a `result` (the action's output, or `{pending: true, consent}` for a consent change that waits for confirmation) |
| daemon → ext | `result` | the answer to an `action` |
| host → ext | `bridge` | `state: "connected"\|"waiting"`, `detail?` |
| ext → host | `start_daemon` | (none) |

- **Handshake.** The daemon expects `native_hello` then `hello`; anything
  else first closes the connection. A different `protocol` major gets
  `{"type":"error","code":"protocol_mismatch"}` and a close. The extension
  sends `hello` when its port opens and again on every `bridge: connected`
  (the native host may have connected to a daemon started later).
- **Pairing and trust.** The trust root is Chrome: it starts the native
  host only for origins in the host manifest's `allowed_origins`, and
  passes the real origin as `argv[1]`. The daemon then checks that the
  extension id in `hello` equals the origin the native host reported, and
  that it is trusted: a built-in id or one listed in `browser.toml`'s
  `extension_ids`. The built-in ids (`builtin_extension_ids` in
  `dispatcher-browser/src/wire.rs`) are the development id
  `iomjdcjlfinnfpgcgbhglkopkcahgiok` (`DEV_EXTENSION_ID`, pinned by the
  `key` in `extension/static/manifest.json`, so an unpacked load of
  `extension/dist` gets it) and the Chrome Web Store id
  `cjggagjjhddnbcmflnhbbcfefbmchclf` (`STORE_EXTENSION_ID`). The store
  build has no `key` (the store refuses one it didn't issue and assigns its
  own id at the first upload), so the store id was set by hand once the
  item existed. Any other id (a fork, a private build) is allowed and
  trusted with `dispatch browser install --extension-id ID` (or
  `DISPATCHER_EXTENSION_IDS`). The bridge socket is reachable only by
  the same OS user, the same boundary as the daemon socket; a same-user
  process could impersonate the extension, but it could already drive the
  daemon as the CLI. There is no extra pairing code: it would add a step and
  no protection against that same user. What the popup turns on is
  confirmed in Dispatcher before it applies ("Confirming consent from the
  popup"), so impersonating the popup grants nothing by itself.
- **Limits.** Daemon → extension messages are refused over 1 MiB before
  they are sent (an in-page request body over ~700 KB fails with
  `invalid_request`). Extension → daemon messages are capped at 64 MiB by
  Chrome, and the bridge reads lines of at most 64 MiB. In-page response
  bodies are capped at 32 MiB by the extension.

### Consent: `browser.toml`

`<config dir>/dispatcher/browser.toml` (`$DISPATCHER_BROWSER_CONFIG`
overrides it), written through `toml_edit` so hand edits and comments stay:

```toml
extension_ids = []                 # extra trusted extension ids (forks, dev builds)

[domains."example.com"]            # covers example.com and its subdomains
cookies = true                     # sync this domain's cookies into the keychain (and allow cookies = "browser" sends)
in_page = true                     # allow request.send with mode = "in_page" here
impersonate = true                 # allow request.send with mode = "impersonated" here (M4)
agents = "allow"                   # "ask" (default) | "allow": see Policy
page_auth = false                  # M4: in-page sends over CDP may borrow the page's Authorization (§8d)
```

- Domains are host names (lowercased, no scheme, port or path; a leading
  `.` is dropped). An entry covers the host and its subdomains; the most
  specific matching entry wins.
- Only the user grants consent: the `browser.*.allow` actions are denied to
  agents and MCP clients (like `secret.*`). Revoking is allowed (with
  approval). The popup's toggles are `action` messages that the daemon
  runs as `Caller::Ui { client: "browser-extension:<id>" }` (a click in the
  browser's own UI, which pages can't reach), only for the actions listed
  above.
  - **Consent changes from the popup are confirmed in Dispatcher** (issue
    #78): the bridge can't tell the popup from another process running as
    the user that reaches its socket with a `native_hello` naming a
    trusted extension (an agent's shell piping frames into `dispatch
    browser native-host`, or writing to the socket directly). So a popup
    action that grants something waits for the user's confirmation in
    the app (or `dispatch approvals` / `dispatch browser consents` in a
    terminal) before it applies; turning things off applies at once. See
    "Confirming consent from the popup" below.
  - A relay whose environment looks like a coding agent's (§8b
    "Agent-driven CLI calls", best effort) sends `agent_env: true` in
    `native_hello`; the peer is marked `agent_relay` (in `browser.status`)
    and its `action` messages are refused outright (`not_allowed`), while
    captures still flow.
- The daemon re-reads the file when an action changes it and pushes the
  new `config` to every peer. Hand edits apply on the next daemon start (or
  the next `browser.*.allow`/`revoke`).

### Confirming consent from the popup

`consent.rs` (pure: what an action changes and the prompt) and the
bridge's pending list.

- **What asks.** Of `POPUP_ACTIONS`: `browser.cookies.allow`,
  `browser.in_page.allow` (and, if ever added to the allowlist,
  `impersonate`/`agents`/`page_auth` `.allow`), and
  `browser.capture.start` without exactly one domain (every site, or
  several). **Capture this site** (one domain) runs at once: it changes no
  consent, Chrome only reports sites it was granted, and captures are
  masked. `capture.groups` and `capture.import` run at once. A grant
  already in place (the domain already has cookie sync, capture of every
  site already running) runs at once too: it changes nothing.
- **How.** The bridge asks core's `ApprovalBroker::ask_patiently` as the
  extension (`Caller::Ui { client: "browser-extension:<id>" }`), with a
  prompt that says what it means ("Chrome extension wants to turn on
  cookie sync for bank.example: the session cookies of that site will be
  stored in your keychain and used by Dispatcher"), `GrantScope::Never`
  (no session grant; "allow for session" counts once) and the context rule
  `builtin:consent` (`CONSENT_RULE`; `PendingApproval::is_consent`). Unlike
  a policy ask it waits the full approval timeout (10 minutes by default,
  `[approvals] timeout`) whether or not an app window or `approvals watch`
  is connected: the user may open the app after clicking. It returns at
  once with the approval; the popup's `action` is answered `{pending:
  true, consent}`, and a task waits for the answer, then invokes the
  action through the registry as the extension (audited like before).
  The same ask while one is pending returns it instead of asking twice.
- **Who answers.** The app (an approval card, below), `dispatch approvals
  [watch|allow <id>]` or `dispatch browser consents allow <id>`, all
  through `approval.respond`, which agents, MCP clients and agent-driven
  CLI calls can never call (§8b). An agent can neither grant the consent
  directly (`BrowserPolicy` denies `*.allow`) nor through the popup path.
- **State the extension sees.** `config.consents` (also `browser.status`
  `consents`) lists the pending ones and, for 10 minutes after they end,
  denied, expired and failed ones (`state`, `message`). Applied and
  withdrawn ones leave the list; the settings show the applied ones. The
  config is pushed when a consent is asked and when it ends.
- **Withdrawing.** A revoke from the popup (`*.revoke`, `capture.stop`)
  applies at once and cancels the pending ask of the same kind and
  domain (the app's card goes away: `ApprovalResolved` `cancelled`), so
  unticking the toggle, or refusing Chrome's site-access prompt (which runs
  the revoke), cancels it.
- **The popup.** A pending change shows its toggle on, with "Waiting for
  confirmation in Dispatcher · 9:41" under it and a box saying to open the
  app (native messaging can't open it) or run `dispatch approvals`, and
  that unticking cancels. A denied one says "Declined in Dispatcher", an
  expired one "Not confirmed in time. Turn it on again to retry." The
  toolbar badge shows `?` while something waits.
- **The app.** The card of a consent ask says "Chrome extension" and
  "Confirm a browser consent", the prompt, "Confirm only if you just asked
  for this in the extension's popup", and **Decline** / **Confirm** (no
  session button). When one arrives the app comes to the front with the
  card focused (⌘↵ confirms), so the flow is one click in the popup and
  one in the app.
- **What it doesn't stop.** A same-user process can still confirm through
  the daemon socket as `Caller::Cli` (or edit `browser.toml`): the same
  boundary as before ("Pairing and trust"). What it stops is a process
  that impersonates the popup turning consent on silently, including a
  coding agent whose relay detection missed it.

### Cookies

- Cookies go only into the `SecretStore`, one entry per allowed domain:
  `SecretKey::new("browser", "cookies", <domain>)`, i.e. keychain service
  `dispatcher:browser`, account `cookies/<domain>`; the value is the JSON
  list of that domain's cookies, wrapped in `Secret`. They are never in
  workspace files, `browser.toml`, logs, events, action outputs or `Debug`
  output. `browser.cookies.list` reports counts and sync times, never names
  or values.
- The extension reads cookies with `chrome.cookies` only for allowed
  domains: once when a domain is allowed, then on `chrome.cookies.onChanged`
  (debounced 1 s, whole-domain snapshot). `browser.cookies.sync` asks for a
  snapshot now. Cookies the extension sends for a domain that isn't allowed
  are dropped and logged (domain only).
- Revoking deletes the keychain entry.
- **Use (M4).** A direct or impersonated `request.send` with
  `cookies = "browser"` gets them through `SyncedSession`, core's
  `BrowserSession` (§6): only for a host whose most specific entry has
  `cookies = true`, filtered by domain, path, `Secure` and expiry, masked
  everywhere, audited as `browser.cookies.use`. In-page requests still use
  the tab's own cookies.

### Capture

- `browser.capture.start { domains?, max? }` turns capture on in every
  peer. The extension listens with `chrome.webRequest` (no debugger, no
  content scripts): `onBeforeRequest` (body), `onSendHeaders`,
  `onCompleted` / `onErrorOccurred`, for the `xmlhttprequest` resource type
  (which includes `fetch`) on the listed domains (all sites when empty),
  skipping extension traffic. Request bodies over 256 KB, and file
  uploads, are left out, with the reason in `body_omitted`; non-UTF-8
  bodies (including compressed ones) are sent as base64. Captures are
  batched every 500 ms.
- The daemon keeps the last `max` (default 500, at most 5 000) in memory,
  with sensitive header values (`Cookie`, `Authorization`, `Set-Cookie`,
  `X-API-Key`, `X-Goog-Api-Key`, and any name `redact` considers
  sensitive) and sensitive JSON/form body fields replaced by `••••` **on
  arrival**: the raw values are never stored. Captures use wider key
  rules than `redact` (`capture::is_capture_sensitive_key`): also the
  names `pwd`, `passwd`, `pass`, `otp`, `totp`, `code`, `pin`, `sid`,
  `sig`, `signature`, `csrf`, `xsrf`, and any name containing `session`,
  `csrf`, `xsrf`, `refresh_token`, `client_secret`, `signature`,
  `passcode`; scalar values of any type (`"pin": 1234`) and name/value
  pairs are masked. A body that parses as JSON is masked whatever its
  content type says (pages send JSON as `text/plain` to avoid a CORS
  preflight), and GraphQL `variables`/`extensions` are masked inside,
  whether they are a JSON object in the body or a JSON string in the query
  or a form field. An `Authorization` value
  keeps its scheme (`Bearer ••••`), so a saved request can say `Bearer
  {{token}}`. Identifiers that are not
  credentials (`X-Goog-Visitor-Id`, `X-Goog-AuthUser`, request ids) are
  kept: requests often need them to replay. Captures are lost when the
  daemon exits.
- **Compressed bodies.** Pages may send request bodies with
  `Content-Encoding` (YouTube's `youtubei` API gzips its JSON). The
  daemon decodes `gzip`, `deflate` (zlib or raw) and `br` on arrival,
  before masking, so the stored body is the masked plain text and the
  capture records `body_decoded_from`. Decoding stops at 1 MiB (against
  decompression bombs). A body that can't be decoded (too large, an
  unsupported coding, binary after decoding) is dropped, not kept as
  opaque unmasked bytes, and the reason goes in `body_omitted`. Decoding
  uses `flate2` and `brotli-decompressor`, already in the tree through
  reqwest.
- `browser.capture.save { capture_id, workspace?, folder?, name?,
  environment?, cookies? }` turns one capture into a workspace request
  through the pipeline below (no deduplication). Browser-controlled
  headers (`Host`, `Sec-*`, `X-Client-Data`, …) are left out, and so are
  `Content-Length` and `Content-Encoding`: the saved body is the decoded
  one (or none) and Dispatcher sends it plain. A JSON body becomes a `json`
  body, any other text body a `text` body with its content type. When the
  saved request has no body although the capture had one (omitted, binary,
  or not reported by the browser), the output's `warnings` say so and why;
  `dispatch browser capture save` prints them. Never a silent empty body.

### From capture to saved requests (issue #58)

The flow the bridge exists for: capture an internal tool behind a browser
login, save its endpoints in one step, and let an agent call them as the
user without ever seeing the session. `flow.rs` is pure (noise, grouping,
conversion); `save.rs` has the actions.

- **Noise.** `noise_reason` leaves out, with a reason: `OPTIONS`
  (`preflight`), ping/beacon resource types and `/collect`, `/beacon`,
  `/telemetry`, `/rum`, `/cdn-cgi` paths (`beacon`), websockets and status
  101 (`websocket`), static resource types, asset extensions and
  `/_next/static/` (`static`), HMR and dev-server pings (`dev_server`), and
  well-known analytics, monitoring, ad and font hosts (`analytics`). The
  extension captures only `xmlhttprequest`, so most of this matters for
  CDP captures and SPAs that fetch assets. `[capture]` in `browser.toml`
  adds `ignore_hosts` (covering subdomains) and `ignore_paths` (globs, `*`
  any characters) as `ignored`, and `builtin_noise = false` turns the list
  off. The file is re-read on every groups/import call, so hand edits apply
  at once.
- **Groups.** Captures group by method, origin and path template: path
  segments that look like ids or tokens become `{id}`: numbers, UUIDs,
  hex of 12+ characters with a digit, 16+ character tokens mixing letters
  and digits, anything with `@`, `%` or `~` (emails, encoded values,
  signed paths), dotted base64url of 20+ characters (JWTs; a short
  lowercase extension like `.min.js` keeps a file name), and 16+
  character alphanumeric runs that look random (Shannon entropy at least
  85% of the maximum for their length, fewer than 30% vowels), so
  `organizationmemberships` stays and `qzxkvbnmplkjhgfd` goes. Key: `GET https://app.example.com/api/users/{id}`.
  The group remembers its count, statuses, query parameter **names**, the
  **names** of credential headers seen, and its representative capture:
  the newest successful one (the newest failure only if none succeeded).
- **Conversion** (`flow::draft`, core's `convert::MaskedTemplater`). The
  representative capture becomes a request named `METHOD /path/{id}` with
  the concrete URL (`{{base_url}}/api/users/42`, so it works as saved), the
  query split into `query`, the kept headers and the body. Values masked on
  arrival become variables, the same header (or parameter, form field,
  JSON key) getting the same variable across the save and different ones
  never sharing one: `Authorization: Bearer ••••` → `Bearer {{token}}`,
  `?api_token=••••` → `{{api_token}}`, `"password":"••••"` →
  `"{{password}}"`. `request.from_inline` (run in-process) then scrubs
  anything credential-like the masking didn't know (`sig=`): those become
  variables too, their values dropped. **Cookies are never copied**: the
  `Cookie` header is dropped and the request gets `cookies = "browser"`
  (`cookies: "auto"`, the default: when the capture had a `Cookie` header
  or the site has cookie sync on; `"browser"` always; `"none"` never).
  Chrome hides `Cookie` from `webRequest` without `extraHeaders`, which the
  extension doesn't ask for, so in practice "auto" follows the site's
  cookie sync; the popup asks for cookie sync from the Save click when
  "Send with my browser session" is ticked. That ask waits for the user's
  confirmation in Dispatcher ("Confirming consent from the popup") while
  the import proceeds at once: the requests are saved with `cookies =
  "browser"`, and the output's `hints` say cookie sync waits for
  confirmation (sends with browser cookies fail until then). Saving is
  writing files the user picked, not a consent, so making it wait would
  only delay the part that needs no confirmation.
- **Environment.** The most captured origin (the `site`'s, when given) is
  `{{base_url}}`; other origins get `<first label>_base_url` variables.
  The environment is `environment` when given (created if missing; an
  error if its `base_url` differs), else the one whose `base_url` is the
  origin, else the default environment if it has no `base_url`, else a new
  one named after the host (`app-example-com`). An agent naming an
  environment that doesn't exist gets the generated key instead: a name
  like `dev` could match an environment allow rule and vouch for the
  captured host. Variables are written by invoking `environment.update`
  through the registry as the caller (so agents get its `always_ask`
  prompt and its own audit record; the bridge holds the registry), and
  the credential variables are
  declared as `[secrets]` **without values** (description: where it came
  from and the `dispatch secret set` command). Values are never stored:
  they were masked before they reached the daemon, and storing what the
  browser sent would plant credentials the user never chose. Agents never
  add `base_url` (or other origins) to an existing environment: changing
  where an existing environment sends requests is the kind of change
  `environment.update` always asks about; they get a new environment
  instead.
- **Deduplication.** `browser.capture.import` skips groups whose key
  matches a request already in the workspace (its URL resolved through the
  environment's vars), reporting `skipped: [{key, reason, existing}]`, so
  saving again after more browsing adds only what is new.
- **Replay.** Saved requests are ordinary requests. A send with `cookies =
  "browser"` gets the synced cookies inside the daemon (`SyncedSession`,
  §6); the response masker masks cookie values that look secret, as for
  any browser-cookie send. For agents, `BrowserPolicy` resolves a
  templated URL's host (from plain variables only, `policy::resolve_send`,
  when the inner policy didn't; that target is handed to `request.send` as
  the one decided on). A per-site `agents = "allow"` skips the prompt only
  when the host is **vouched for**: a literal in the saved request file,
  or a resolved host every byte of which came from the environment's own
  vars (`host_from_environment` and not `host_from_caller`). A host from
  `overrides.url`, an inline request, `vars` or run vars is always asked.
  Inline requests with `cookies = "browser"` or `mode = "in_page"` count
  as session sends too. The prompt says what it uses: "MCP
  client "x" wants to send GET https://app.example.com/api/me (environment
  dev) using your browser session for app.example.com, with your browser
  cookies (synced to the keychain; added inside Dispatcher, never shown to
  the agent)." "Allow for session" covers that host, environment and
  method class only (`AskScoped`); an unknown host asks every time. If a
  browser-session send changes between the check and the send (a file
  edited during the approval), `request.send` refuses it outright instead
  of re-checking the core rules, which know nothing about the session.
- **Agents read summaries only.** `browser.capture.groups` has no header
  values, query values or bodies, but still says which sites the user
  works on, so it is a session action: asked per `site` (every site when
  none is named) unless the site has `agents = "allow"`. `browser.captures` (raw captures) is denied to agents
  and MCP clients (`USER_ONLY_READS`) and hidden from MCP: masking catches
  the usual credentials, but a page can put a secret in any header, body
  or path. `browser.capture.import` and `.save` are session actions
  (asked unless every site involved has `agents = "allow"`; the hosts come
  from `site`, else from the group keys), and their prompt says they save
  what the browser sent (bodies, query values, headers) into workspace
  files. For agents, `browser.capture.save` leaves `request` out of its
  output, and `import` returns only ids, methods and URLs.
- **Where the user does it.** The popup lists the current site's groups
  under **Capture this site** (refreshed as captures arrive), with a
  workspace choice when several are open in the daemon and **Save to
  workspace**; the CLI has `capture groups` and `capture save` (picker,
  `--all`, `--match`); the app's palette runs "Browser: Save Captured
  Requests" (`browser.capture.import` for the open workspace) and
  summarizes the result. The site's guide (`/guides/browser-sessions/`)
  walks through it with the demo API's cookie session, whose sign-in page
  now calls `/session/me` and `/users/:id` with `fetch` once signed in, so
  there is something to capture.

### In-page transport

`InPageTransport` is installed into `Transports` for `SendMode::InPage`.
For a send it:

1. checks that the URL's host has `in_page = true` (else `invalid_request`,
   naming `dispatch browser in-page allow <domain>`);
2. records an audit entry (below) with the real caller;
3. sends `fetch` to the newest peer, which runs it with
   `chrome.scripting.executeScript` in the first tab whose origin matches
   the URL (in the extension's isolated world, so the page can't patch
   `fetch`; it is still same-origin with the page and sends its cookies).
   No matching tab is `no_tab`, a `connect` error naming the origin;
4. maps the `result` to a `TransportResponse` (status, final URL, headers
   readable by the page, body, total time; `http_version` is `in-page`).

`Transport::send_as(request, caller, cancel)` (core, default: `send`) is how
`request.send` passes the caller to transports; only the in-page transport
uses it. Browser rules apply: forbidden headers (`Cookie`, `Host`, `Origin`,
…) are dropped by `fetch`, CORS applies to cross-origin URLs, `Set-Cookie`
isn't readable, and redirects can be followed or returned opaque.
Cancelling drops the pending call; the extension's late answer is ignored.

### Policy and audit (§9)

- **Policy.** `BrowserPolicy` wraps the host's policy (only for agents and
  MCP clients; `Ui` and `Cli` stay allowed):
  - `browser.cookies.allow`, `browser.in_page.allow`,
    `browser.impersonate.allow`, `browser.agents.allow` and
    `browser.page_auth.allow` (M4) are denied:
    consent is the user's;
  - `browser.captures` (raw captures) is denied: agents get
    `browser.capture.groups`, a summary without values (see "From capture
    to saved requests");
  - the actions that touch the browser session (`browser.capture.start`,
    `browser.capture.groups`, `browser.capture.save`, `browser.capture.import`,
    `browser.cookies.sync`) are
    **always asked**, even when a user rule in `policy.toml` would allow
    them, unless every domain they involve (`domain`, `domains`, or the
    capture's host, `site`, or the hosts of `groups` keys; none named
    means every site) has `agents = "allow"`,
    which allows them outright. A `deny` from the inner policy still wins;
  - the rest follow the inner policy: `browser.status`, `browser.domains`
    and `browser.cookies.list` are reads (allowed), revokes and
    `capture.stop`/`clear` are writes (asked by default);
  - `request.send` of a request whose mode (after `overrides`) is
    `in_page`, or whose `cookies` is `browser` (M4: sending with the
    synced session), is asked the same way, by the host of its URL when
    the URL is literal; a templated host can't be checked, so it is asked.
    An impersonated send without browser cookies doesn't touch the browser
    session, so the inner policy decides (agents: asked, as for any
    external action); its per-domain enablement is still enforced by
    `request.send`. In-page sends are asked the same way whichever path
    they take (the extension, or a CDP session, §8d), and whether or not
    the domain has `page_auth`;
  - the agent browsing actions (`browser.navigate`, the page actions,
    `browser.eval`) are decided per host of the CDP session, with scoped
    or non-grantable approvals (§8d, "Policy").
- **Audit.** The daemon's `FileAudit` records every `browser.*` invocation
  from any caller (not only agents and MCP), and the in-page transport
  records each in-page fetch as `browser.in_page.fetch` with its caller,
  method, redacted URL and outcome. Each send with browser cookies is
  recorded as `browser.cookies.use` with its caller, host and cookie count.

### Actions

| id | effect | input → output |
|---|---|---|
| `browser.status` | read | `{}` → `{ connected, peers: [{extension_id, version, user_agent, connected_ms}], bridge_socket, capture: {active, domains, count}, domains: [DomainSettings], sessions (M4), consents?: [PeerConsent], hint? }` |
| `browser.domains` | read | `{}` → `{ config_path, domains: [{domain, cookies, in_page, impersonate, agents, page_auth}] }` |
| `browser.cookies.list` | read | `{}` → `{ domains: [{domain, stored_count?, synced_ms?}] }` (no names, no values) |
| `browser.cookies.allow` | write | `{ domain }` → `{ domain, settings }`; the extension syncs at once |
| `browser.cookies.revoke` | write | `{ domain }` → `{ domain, settings, deleted }` |
| `browser.cookies.sync` | external | `{ domain? }` → `{ domains: [{domain, count}] }` |
| `browser.in_page.allow` / `.revoke` | write | `{ domain }` → `{ domain, settings }` |
| `browser.impersonate.allow` / `.revoke` | write | `{ domain }` → `{ domain, settings }` (M4) |
| `browser.agents.allow` / `.revoke` | write | `{ domain }` → `{ domain, settings }` |
| `browser.capture.start` | external | `{ domains?, max? }` → `{ active, domains, count, peers }`; `failed` (`details.kind: not_connected`) without an extension or a CDP session (M4) |
| `browser.capture.stop` | write | `{}` → `{ active, domains, count, peers }` |
| `browser.captures` | read | `{ limit? (50, ≤500), after?, domain? }` → `{ captures: [Capture], total, active }` |
| `browser.capture.save` | write | `{ capture_id, workspace?, folder?, name?, environment?, cookies? }` → `request.create`'s output plus `body_decoded_from?`, `warnings?`, `environment?`, `secrets?`, `hints?` |
| `browser.capture.groups` | read (asked per site for agents) | `{ site?, include_noise? }` → `{ groups: [{key, method, origin, host, path, count, capture_id, statuses, query?, credentials?, has_body, last_ms}], total, noise?, active, workspaces: [{id, name, root}] }` |
| `browser.capture.import` | write | `{ workspace?, site?, groups?, match?, include_noise?, folder?, environment?, cookies?: "auto"\|"browser"\|"none", dry_run? }` → `{ saved: [{key, id?, revision?, name, method, url, browser_cookies, count, warnings?}], skipped?, environment?: {name, base_url, created, vars_added?, default}, secrets?: [{variable, source, existing}], noise?, dry_run, hints? }` |
| `browser.capture.clear` | write | `{}` → `{ cleared }` |

`Event::BrowserChanged { connected, peers, capturing, captured, sessions }`
is emitted when a peer connects or leaves, capture starts or stops, a CDP
session starts or stops (M4), and when captures arrive (at most every
500 ms).

### Install

`dispatch browser install [--browser chrome|chromium|brave|edge]...
[--extension-id ID]... [--print]` writes:

- a wrapper script `<data dir>/dispatcher/browser/native-host` (mode 0755):
  `exec '<dispatch exe>' --socket '<daemon socket>' browser native-host "$@"`.
  A manifest's `path` can't carry arguments, and Chrome starts hosts with
  its own environment, so the subcommand and the socket are baked in;
- `rs.dispatche.dispatcher.json` in each browser's `NativeMessagingHosts`
  directory, for the browsers given (default: every one whose profile
  directory exists, else Chrome):

  | browser | macOS (`~/Library/Application Support/…`) | Linux (`~/.config/…`) |
  |---|---|---|
  | Chrome | `Google/Chrome` | `google-chrome` |
  | Chromium | `Chromium` | `chromium` |
  | Brave | `BraveSoftware/Brave-Browser` | `BraveSoftware/Brave-Browser` |
  | Edge | `Microsoft Edge` | `microsoft-edge` |

  with `allowed_origins` = the built-in ids (the development id, then the
  store id) plus every `--extension-id`. Without
  `--extension-id`, the comma-separated `DISPATCHER_EXTENSION_IDS` is
  used. Extra ids are also added to `browser.toml`'s `extension_ids`, so
  the daemon trusts them.

`dispatch browser uninstall` removes both. Windows (registry keys) is
deferred with the Windows named pipe.

The same as actions (`host_setup.rs`), for the app's Settings window:

| id | effect | input → output |
|---|---|---|
| `browser.host.status` | read | `{}` → `{ supported, can_install, wrapper_path, wrapper_installed, wrapper_exe, wrapper_socket, dispatch_exe, extension_id, extension_ids, browsers: [{browser, label, detected, manifest_path, installed, needs_repair, problem?}] }` |
| `browser.host.install` | write | `{ browsers? }` → `{ wrapper_path, browsers, manifests, allowed_origins, status }` |
| `browser.host.uninstall` | write | `{ browsers? }` → `{ removed, status }` |

- A manifest needs repair when it isn't valid JSON, points elsewhere, its
  wrapper (or the executable the wrapper runs) is gone, or its
  `allowed_origins` lacks one of `extension_ids` (the development and
  store ids, then those trusted in `browser.toml`), as a manifest written
  before the store id was known does.
- Install keeps the extension ids trusted in `browser.toml`. Uninstalling
  some browsers keeps the wrapper while another browser's manifest uses it.
- Installing needs the `dispatch` executable: the module's
  `NativeHostSetup` service, set with `HostBuilder::native_host(exe,
  socket)`. The daemon passes its own (stabilized) executable, the CLI's
  embedded host too, the app's embedded host its bundled `dispatch`.
  Without one, install is `unsupported`; status works anyway.
- Both writes are in `USER_ONLY_ACTIONS`: agents and MCP clients are
  denied.
- Install refuses an executable under `/Volumes/` (the app run from its
  disk image) or in an `AppTranslocation` copy: the host would break once
  the image is ejected. Status reports it as `install_problem` with
  `can_install: false`; install fails with `details.kind:
  unstable_executable`.

### Failure modes

| situation | what the user sees |
|---|---|
| host manifest missing | the popup: "native host not installed: run `dispatch browser install`" (`chrome.runtime.lastError` on connect) |
| daemon not running | the popup: "daemon not running" with a **Start daemon** button; `browser.status` in an embedded CLI: `connected: false` and the hint |
| extension not connected | `browser.status` `connected: false`; in-page sends: `transport`, `kind: connect`; `capture.start`/`cookies.sync`: `failed`, "the browser extension is not connected" |
| untrusted extension id | the bridge closes the connection and logs the id; `dispatch browser install --extension-id ID` trusts it |
| protocol mismatch | the popup shows the versions; update the extension or `dispatch` |
| no site access for a domain | the popup: "Grant access" with the domains; in-page sends and `cookies.sync`: `no_host_access` ("open its popup on that site and click Grant access"), tried on the next Chrome profile first; capture records nothing there |
| no tab for an in-page origin | `transport`, `kind: connect`, "open a tab on https://… first" |
| service worker restarts | the extension reconnects with backoff; the daemon drops the old peer when its native host exits |

### The extension (`extension/`)

TypeScript, built with `tsc` only (no bundler): `pnpm build` compiles
`src/` to `dist/` as ES modules and copies `static/` (manifest, popup,
icons). `pnpm build:store` builds the Chrome Web Store package the same
way into `dist-store/`, drops the manifest's `key` (the store assigns its
own id and refuses a key it didn't issue; the dev build keeps it for a
stable unpacked id) and writes `dispatcher-extension-<version>.zip`
(`scripts/store.ts`: a small deterministic zip writer, sorted entries,
fixed timestamps; source maps and `.ts` files are refused). `--version`
sets the manifest version from a release tag: Chrome versions are
numeric, so `0.2.0-rc.1` becomes `version` `0.2.0` with `version_name`
`0.2.0-rc.1`. The listing text, permission justifications, icons and promo
tile live in `extension/store/` (`render.sh` renders the PNGs).
`pnpm typecheck` is `tsc --noEmit`; `pnpm test` runs `node:test` on the
`.ts` files directly (Node's type stripping, hence `erasableSyntaxOnly`
and `.ts` import specifiers that `rewriteRelativeImportExtensions` turns
into `.js`).

- `bridge.ts`: the protocol state machine (hello on `bridge: connected`,
  welcome and config, `fetch` and `cookies.get` answered with consent
  re-checked, popup actions with a 30 s timeout), with Chrome's APIs
  injected so it runs under `node:test`.
- `capture.ts`: correlates `webRequest` events into captures and batches
  them. `fetch.ts`: tab choice (exact origin; the active tab, else the most
  recently used) and `pageFetch`, which `executeScript` serializes, so it
  uses nothing from its module. `cookies.ts`: `chrome.cookies` mapping.
- `background.ts` wires them to Chrome: `connectNative` with reconnect
  backoff (1 s doubling to 60 s; 30 s while the host isn't installed), the
  listeners at top level (MV3 service workers restart), the badge (`REC`
  while capturing, `off` when not connected).
- `popup.ts`: status, **Start daemon** / **Retry**, and for the current
  tab's site the cookie and in-page toggles and **Capture this site**,
  with the state of consent changes waiting for confirmation
  (`consents.ts`, pure).
- `access.ts`: which sites the configuration needs and which Chrome
  hasn't granted (see "Site access").
- Permissions: `nativeMessaging`, `cookies`, `webRequest`, `scripting`,
  `activeTab`, and `<all_urls>` as an **optional** host permission only.
  `extension/store/listing.md` justifies each one for the store review;
  `scripts/store.test.ts` fails when the manifest and that list differ.

### Site access (optional host permissions)

The extension is installed with no host access. Chrome grants it per
site, when the user asks:

- **Requested from the popup.** Turning on cookie sync or in-page requests,
  or clicking **Capture this site**, starts `chrome.permissions.request`
  for that domain (`*://d/*` and `*://*.d/*`, matching how a
  `browser.toml` entry covers subdomains; an IP address gets only the
  first) straight from the click (Chrome requires a user gesture), and
  runs the `browser.*` action at once, without waiting for the answer
  (a consent change is then pending until confirmed in Dispatcher, see
  "Confirming consent from the popup").
  If the popup closes during Chrome's prompt, the setting is already on
  (or asked) and a grant takes effect when given (`permissions.onAdded`
  re-syncs). A refusal runs the matching revoke or `capture.stop`, which
  also withdraws a pending ask. `activeTab` lets the
  popup read the current tab's URL before any access is granted.
- **Given back when unused.** The popup records (in its `localStorage`)
  the domains it asked access for. After a revoke or `capture.stop` it
  removes the access of recorded domains that no setting or capture
  filter covers any more. Access granted through Chrome's own menus is
  never removed, and nothing is removed while all sites are granted.
- **Which grant counts.** Cookie reads need both patterns of the domain
  (cookies are shared across schemes and subdomains). An in-page fetch
  needs only its URL's own scheme and host (`https://h/*`), so a grant
  from Chrome's site-access menu is enough there.
- **Settings made elsewhere.** A domain allowed from the CLI or the app, or a
  capture an approved agent started, can't prompt (no gesture in the
  browser). The popup compares the configuration (domains with `cookies` or
  `in_page`, the capture filter) with `chrome.permissions.contains` and
  shows **Grant access** for the missing ones. A capture with no filter
  (every site) asks for `<all_urls>`, which is why that is the optional
  pattern: a user who wants everything grants it once, explicitly.
- **Without access, nothing is read and nothing is lost.** Chrome fires
  `webRequest` events and returns cookies only for granted sites, so
  capture simply sees nothing there. The bridge checks access before
  `cookies.get` and `fetch` and answers `no_host_access` (the in-page
  transport tries the next peer, then reports `invalid_request` with the
  message). A cookie snapshot isn't sent without access: Chrome would
  return an empty jar and the daemon would replace the stored cookies with
  it. `chrome.permissions.onAdded`/`onRemoved` re-sync the allowed domains.
- **Why not `<all_urls>` at install.** It was the first design (one grant,
  no click per domain). The store treats broad host access as a reason for
  in-depth review and shows "read and change all your data on all
  websites" at install, for an extension that touches only the sites the
  user enables. Every feature is already per domain and user-initiated in
  `browser.toml`, so asking Chrome at the same moment costs one prompt per
  site and makes Chrome's own site-access UI match Dispatcher's consent.
  `browser.toml` stays the consent layer; host access is Chrome's
  enforcement of it.
- **What capture loses.** Chrome's `webRequest` needs access to both a
  request's URL and its initiator. "Capture this site" grants the tab's
  site, which covers the site's own and its subdomains' APIs; a request to
  another site's API (from `app.example.com` to `api.other.io`) is seen
  only once that site is granted too (capture it as well, or grant all
  sites). Not yet tried in a real browser: the prompt flow above, on
  every platform.

### Deferred

- CDP (M4, §8d): full-fidelity capture, in-page without an open tab and
  Chrome without the extension are built on a Dispatcher-launched Chrome;
  `chrome.debugger` in the extension (the real profile) is deferred there.
  WebSocket capture and timings stay deferred.
- Re-adding synced cookies for the new origin after a cross-origin
  redirect, and storing `Set-Cookie` answers back into the jar (synced
  cookies in direct/impersonated sends shipped in M4, §6).
- Windows native-host registration; Firefox (`runtime.connectNative` works,
  but its manifest format and ids differ).
- App UI beyond a status indicator and the palette (which runs
  `browser.capture.import`): a captures panel with per-endpoint picking,
  and domain toggles.
- Storing a credential the browser sent (an `Authorization` token) as a
  secret on the user's confirmation: captures mask it on arrival, so the
  flow declares the secret and the user sets it. Keeping raw values in
  memory for a confirm step would undo "never stored".

## 8d. Agent browsing over CDP (M4)

> **Parked (§14).** Off by default since #59: the actions below exist only
> with `agent_browsing = true` in `browser.toml` (or
> `DISPATCHER_AGENT_BROWSING=1`), and the CLI commands are hidden.

Agents (the built-in one, Claude Code through `dispatch mcp`) can drive a
browser: open a page, read it as an accessibility snapshot, click, type,
take screenshots. The same Chrome DevTools Protocol (CDP) connection also
closes M3's gaps: full-fidelity capture, in-page requests without an open
tab, and page-computed auth headers.

### Decision: a Dispatcher-launched Chrome over a pipe

Two ways to get a CDP session were considered:

- **A. A dedicated Chrome that Dispatcher launches**, with its own profile
  directory and `--remote-debugging-pipe`, driven from Rust.
- **B. The extension's `chrome.debugger` API** on the user's real profile.

**A is built; B is deferred.** Reasons:

- **Isolation is the safe default for agents.** An agent browsing in the
  user's real profile acts with every session the user has (mail, bank,
  admin consoles). The dedicated profile starts logged out; the user logs in
  there only where they want the agent to act (the window is visible by
  default). Recent Chrome also refuses remote debugging on the default
  profile, so A is the only way to use CDP outside the extension.
- **A works without the extension** (and headless, for CI-like use), and
  gives the whole protocol: accessibility tree, input events, screenshots,
  response bodies.
- **B costs every extension user** the `debugger` permission (Chrome's
  scariest install warning, "read and change all your data") and shows a
  "being debugged" infobar while attached. Its value, full-fidelity capture
  of the user's *real* session, is real but narrower; it is recorded under
  "Deferred".

**Pipe, not port.** `--remote-debugging-port` opens a TCP listener on
loopback that any local process, of any user, can drive without
authentication: the whole browser, its cookies included.
`--remote-debugging-pipe` uses two inherited file descriptors (Chrome reads
commands on fd 3 and writes on fd 4, each message a JSON object followed by
a NUL byte), so only the daemon can talk to the browser. It also needs no
WebSocket dependency. The workspace forbids `unsafe`, so the fds are not
mapped with `pre_exec`/`dup2`: Chrome is started through
`/bin/sh -c 'exec "$0" "$@" 3<&0 4>&1 </dev/null >/dev/null'`, which turns
the child's stdin/stdout pipes into fds 3 and 4 (`exec` keeps the pid, so
killing the child kills Chrome).

**A small hand-rolled client, not `chromiumoxide`.** chromiumoxide connects
over the WebSocket port (the attack surface above), generates bindings for
the entire protocol (a large, slow-compiling crate that churns with every
Chrome release) and brings its own runtime glue. Dispatcher uses about 30
methods. `dispatcher_browser::cdp` is a client over `serde_json::Value`
(commands with ids, responses matched by id, events broadcast with their
`sessionId`), generic over `AsyncRead`/`AsyncWrite`, so the tests drive it
with an in-memory fake browser.

### Sessions

- **`CdpSessions`** is a registry service in `dispatcher-browser`
  (keyed `Arc<CdpSessions>`, next to the bridge). A session (`s1`, `s2`, …)
  is one Chrome process, its CDP client, one **page** (the tab the agent
  drives) and any background tabs it opened for in-page requests.
- **Where it lives.** In the process that hosts the registry, i.e. the
  daemon. The CLI's `dispatch browser session|navigate|…` commands use the
  daemon and start it if needed (like `dispatch agent`); with `--no-daemon`
  a session ends with the command. A running session counts as work, so an
  idle daemon doesn't exit under it. Daemon shutdown closes every session
  (`Browser.close`, then a kill after 3 s); a session whose Chrome exits
  (the user closed the window) is dropped and announced.
- **Executable.** `$DISPATCHER_CHROME`, else the first of Google Chrome,
  Chrome for Testing, Chromium, Brave, Edge in the usual macOS and Linux
  locations. Never from action input: an agent must not choose a program
  to run.
- **Profiles.** `browser.session.start { profile? }` (default `default`,
  `[a-z0-9_-]{1,32}`) uses `<data dir>/dispatcher/browser/profiles/<name>`
  (mode 0700; `$DISPATCHER_BROWSER_DATA` replaces
  `<data dir>/dispatcher/browser`, which also holds `screenshots/`). A
  profile persists across sessions (logins survive); one running session
  per profile (Chrome locks it). `--no-first-run`,
  `--no-default-browser-check`, `--disable-sync`; the window is visible
  unless `headless: true` (`--headless=new`).
- **Events.** `BrowserChanged` gains `sessions` (running CDP sessions);
  `browser.status` reports them too.

### Actions

| id | effect | input → output |
|---|---|---|
| `browser.session.start` | write | `{ profile?, headless? }` → `{ session, profile, profile_dir, headless, browser_version, url, title, started_ms, approved_hosts, background_tabs, hint }` |
| `browser.session.stop` | write | `{ session? }` → `{ session, stopped }` |
| `browser.session.list` | read | `{}` → `{ sessions: [same as start, without hint], data_dir }` |
| `browser.navigate` | external | `{ session?, url, wait?: "load"\|"domcontentloaded"\|"none", timeout_ms? }` → `{ session, url, title, status?, loaded, hint? }` |
| `browser.snapshot` | read | `{ session?, max_chars? }` → `{ session, url, title, snapshot, refs, truncated }` |
| `browser.click` | external | `{ session?, ref }` → `{ session, url, title, navigated }` |
| `browser.type` | external | `{ session?, ref, text, clear?, submit? }` → `{ session, url, title, navigated }` |
| `browser.screenshot` | read | `{ session?, format?: "png"\|"jpeg", full_page?, inline? }` → `{ session, url, title, path, mime_type, bytes, base64?, note? }` |
| `browser.wait_for` | read | `{ session?, text?, selector?, url_contains?, timeout_ms? }` → `{ session, url, title, elapsed_ms }` |
| `browser.eval` | external | `{ session?, expression }` → `{ session, value, type, truncated }` |
| `browser.page_auth.allow` / `.revoke` | write | `{ domain }` → `{ domain, settings }` |

`session` may be omitted when exactly one session runs (like `workspace`).

- **Snapshots are for LLM context, not HTML dumps.** `browser.snapshot`
  reads `Accessibility.getFullAXTree` and renders an indented outline:
  one line per meaningful node (`- link "Sign in" [ref=e42]`,
  `- heading "Docs" [level=2]`, `- textbox "Email" [ref=e57]: ada@…`),
  skipping ignored and purely structural nodes and folding static text into
  its parent. Interactive roles (links, buttons, text fields, checkboxes,
  options, tabs, …) get a `ref`: `e<backendDOMNodeId>`, stable for the
  document and needing no table; after a navigation an old ref fails with
  "take a new snapshot". Output is capped at `max_chars` (default 12 000,
  at most 100 000) with `truncated: true`. Password fields never show a
  value.
- **Click** resolves the ref (`DOM.resolveNode`), scrolls it into view,
  and dispatches a real mouse press/release at the centre of its content
  quad (`Input.dispatchMouseEvent`), falling back to `element.click()` when
  it has no box. **Type** focuses the element and uses `Input.insertText`
  (`clear` selects the content first; `submit` presses Enter).
- **Screenshots** are written to `<data dir>/dispatcher/browser/screenshots/`
  (0700, files 0600; the 50 newest are kept) and returned as a path, which
  agents on the same machine (Claude Code) can open. `inline: true` adds
  base64 when the image is at most 1 MiB.
- **Only `http(s)` and `about:blank`** can be navigated to, for every
  caller: `file:` would read local files, `javascript:`/`data:` would run
  arbitrary code, `chrome:` reaches browser settings.

### Policy (agents and MCP clients)

`BrowserPolicy` extends to these actions. `Ui` and `Cli` callers are
allowed (except the hard refusals below, which apply to everyone).

- **`browser.navigate` is approved per host.** Allowed when the URL's host
  has `agents = "allow"` in `browser.toml`, or was already approved in this
  browser session; otherwise asked, naming the URL. An approval adds the
  host to the session's approved hosts. `allow_session` remembers the grant
  for that caller, `browser.navigate` **and that host only** (a scoped
  grant, below), so approving `docs.rs` never approves `bank.com`.
- **Page actions** (`snapshot`, `click`, `type`, `screenshot`, `wait_for`)
  are allowed when the page's current host is approved in the session (or
  `agents = "allow"`) and **denied** otherwise, with a hint to call
  `browser.navigate` for that URL (which asks). A link or redirect that
  leaves the approved hosts therefore stops the agent until the user
  approves the new host. Handlers re-check the host when they run, since
  the page can navigate between the policy check and the action.
- **`browser.eval` is always asked and never grantable** (`allow_session`
  counts as `allow_once`), even on `agents = "allow"` domains: arbitrary
  script can read tokens from storage and act as the page. It is offered
  because some pages can't be driven otherwise, and every call is visible.
- **`browser.session.start`/`stop`** follow the inner policy (write: asked
  by default; a `policy.toml` rule can allow them).
- **`browser.page_auth.allow`** is user-only, like the other consents.
- **Typing credentials is refused** for every caller: `browser.type` into
  an `<input type=password>`, or a field whose `autocomplete` is
  `current-password`, `new-password`, `one-time-code` or a `cc-*` value,
  fails with `denied` ("type it yourself in the Dispatcher browser
  window"). Agents never handle the user's credentials (§9).
- **Audit.** Every `browser.*` call is already audited for every caller.

**Scoped approvals (core).** `Decision::AskScoped { prompt, scope }` joins
`Ask(prompt)`. With `scope: Some(key)`, `allow_session` stores a grant for
(caller, action, key) and only that triple skips the prompt later; with
`None` nothing is remembered and `allow_session` acts as `allow_once`.
`PendingApproval` and `ApprovalRequested` carry `grantable` and
`grant_scope`, so the app and `dispatch approvals` offer "allow for the
session" only when it means something and say what it covers;
`SessionGrant` carries its `scope`.

### Full-fidelity capture over CDP

While capture is on (`browser.capture.start`), every CDP session feeds the
same capture buffer as the extension, through the same masking on arrival:

- `Network.requestWillBeSent` (+ `…ExtraInfo`: every header the network
  stack sent, cookies included, which `webRequest` hides) for XHR and
  fetch requests on the capture's domains; request bodies via
  `Network.getRequestPostData`;
- `Network.responseReceived` (+ `…ExtraInfo`) for status and headers;
- on `Network.loadingFinished`, the **response body**
  (`Network.getResponseBody`, at most 256 KiB, text only; sensitive JSON and
  form fields masked like request bodies) in the new `response_body`
  field, with `response_body_omitted` saying why when it is missing.

Captures record their `source` (`extension` or `cdp:<session>`; the
daemon sets it, the extension can't). `browser.capture.start` works with
a CDP session and no extension. Background tabs opened for in-page
requests are followed too.

`browser.status` reports `sessions` (running CDP sessions).

### In-page requests without an open tab

`InPageTransport` tries the extension first (the user's real session, M3).
When no extension is connected or none has a tab on the origin (`no_tab`),
and a CDP session runs, it uses the session's tab on that origin, or opens
a **background tab** on the origin (`Target.createTarget`,
`background: true`, kept for later sends and closed with the session). The
`fetch` runs in an isolated world (`Page.createIsolatedWorld`), like the
extension's, so page scripts can't patch it. Consent (`in_page = true`),
policy and audit are unchanged. Responses are capped at 32 MiB.

### Page-computed auth headers (`page_auth`)

Some sites authenticate API calls with a header their own JavaScript
computes from a cookie at send time: Google's
`Authorization: SAPISIDHASH <ts>_<sha1(ts SAPISID origin)>`. Capture masks
it (correctly), so a replayed in-page request comes back logged out. With
the user's per-domain opt-in, an in-page send over CDP can borrow the
page's latest such header:

- **Consent.** `page_auth = true` in `browser.toml`, set only by the user
  (`browser.page_auth.allow`, `dispatch browser page-auth allow <domain>`).
- **Observation.** For hosts with `page_auth`, the session watches the
  page's own requests (`Network.requestWillBeSent`, which already reports
  headers set by script) and keeps the latest `Authorization` value per
  request origin, in memory only, as a `Secret`, for 5 minutes. Nothing is
  observed for other hosts.
- **Use.** An in-page send over CDP to an origin with `page_auth`, whose
  request has no `Authorization` of its own, gets the borrowed value added
  to its `fetch`. The response, `request.send`'s output, captures, events,
  logs and the audit never contain it; the audit record says
  `page_auth: true`.
- **Why this is safe enough.** It grants nothing in-page mode doesn't
  already: the header is derived from cookies the in-page `fetch` sends
  anyway, it goes only to the origin the page itself sent it to, it lives
  minutes in memory, and both `in_page` and `page_auth` are the user's
  per-domain choices (agents still need approval for in-page sends). The
  value is never persisted: a saved request can't replay it later.
- **Why not `Fetch` interception.** Pausing requests (`Fetch.enable`) to copy
  the header would stall every request of the page for a round trip to the
  daemon; observing `Network` events is passive and sees the same headers.

### Deferred

- **Option B** (`chrome.debugger` in the extension): full-fidelity capture
  and page-auth borrowing in the user's real profile, behind an optional
  permission requested at first use, attached only while a capture runs on
  allowed domains.
- Page-auth borrowing over the extension path (the extension could keep the
  latest header per origin from `webRequest.onSendHeaders` the same way).
- Several pages per session for agents (`browser.tab.*`), file uploads,
  dialogs (`Page.javascriptDialogOpening` is auto-dismissed), downloads,
  WebSocket capture, MCP image content for screenshots, Windows.

## 9. Security model (forward-looking)

- **Cookies and tokens are credentials.** They live only in the OS keychain,
  never in workspace files or logs.
- **Imported credentials (M3).** A pasted cURL command or a HAR file
  usually carries a live session. `import.curl`, `request.from_curl`,
  `import.har` and `import.http` look for `Authorization`, `Proxy-Authorization` and `Cookie`
  headers, headers whose names hold `token`, `secret`, `password`,
  `api_key`/`api-key`, `session` or `x-auth`, and query parameters or form
  fields with sensitive names (`access_token`, `api_key`, `password`,
  `key`, ...). `credentials` picks what happens:
  - `variable` (default): the value becomes a `{{variable}}` (`Bearer
    {{token}}`, `{{cookie}}`, `{{x_api_key}}`) and is not written anywhere.
    The same value maps to the same variable across a HAR file; different
    values get `_2`, `_3`. The output lists each credential (location,
    name, variable, count), never its value.
  - with `secret_env: "<env>"`, the values are also stored in the secret
    store (keychain) under that environment and declared in its `[secrets]`
    (comments kept). Names the environment already uses are avoided
    (`token` becomes `token_2`), so an import never replaces a stored secret.
  - `drop` removes them; `keep` writes them verbatim (the user's choice).

  We chose placeholders over dropping by default because the request then
  still documents which credential it needs, and the user can fill it in
  from the environment. `keep` and `secret_env` are refused (`denied`) to
  `Agent` and `Mcp` callers, consistent with `secret.*`: no agent can plant
  a stored credential or write one into git-tracked files.
- **Browser cookie sync (M3)** is opt-in per domain, with an allowlist stored in
  local config (`browser.toml`) and explicit consent that only the user can
  give (§8c).
- **Every agent and MCP invocation is audited** to an append-only JSONL file:
  timestamp, caller, action, redacted input, outcome. Actions that touch a
  browser session are always audited and always need approval, unless the user
  sets a per-domain policy (`agents = "allow"` in `browser.toml`, §8c).
- **Agent browsing (M4)** runs in a Dispatcher-launched Chrome with its own
  profile, reached over a pipe rather than a debugging port (§8d). Agents
  are approved per host, `browser.eval` is asked every time, and nobody can
  type into password or one-time-code fields through Dispatcher.
- **Impersonation and in-page modes** are for the user's own apps and authorized
  testing. The README says so, and the modes need explicit per-domain
  enablement: `in_page = true` / `impersonate = true` in `browser.toml`,
  granted only by the user (`browser.*.allow` is denied to agents and MCP
  clients). `request.send` enforces impersonation consent through core's
  `BrowserSession` service and refuses impersonated sends when no such
  service is installed (M4).
- **Sending with the browser session (M4).** `cookies = "browser"` sends
  synced cookies only to hosts with cookie consent, masks them like secrets,
  audits each use and always asks agents and MCP clients first unless the
  domain has `agents = "allow"`.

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
- **Browser (CDP, M4):** the CDP client against an in-memory peer; sessions,
  actions, policy, capture and in-page fetches against a fake Chrome
  (`tests/cdp.rs`, injected with `CdpSessions::set_launcher`). One
  `#[ignore]` test drives a real headless Chrome when
  `DISPATCHER_TEST_CHROME=1` and checks that no Chrome is left behind.
- **App:** `#[gpui::test]` for view-model logic such as palette filtering and
  editor-to-patch conversion. No pixel tests in M1.
- **CI (GitHub Actions):** a matrix of `ubuntu-latest` and `macos-latest`
  running fmt, clippy and tests. It uses `Swatinem/rust-cache`, and on Linux
  installs the GPUI system packages.
  - fmt: `cargo fmt --check`
  - clippy: `cargo clippy --workspace --all-targets -- -D warnings`
  - tests: `cargo test --workspace`
  - The default build has no `impersonate` (§14), so no BoringSSL, cmake or
    libclang. A separate `impersonate` job (Linux, not required) installs
    `cmake clang libclang-dev` and runs clippy and tests on
    `dispatcher-http`, `dispatcher-host` and `dispatcher-cli` with
    `--features dispatcher-cli/impersonate`, so both configurations stay
    green.

## 12. Website and generated docs

The website, dispatche.rs, is a static Astro + Starlight site in `site/`
(pnpm, TypeScript strict), served from Cloudflare Workers static assets.

- **Reference pages come from the code, so they can't go stale.** The hidden
  `dispatch docs export --out DIR` (`dispatcher-cli/src/commands/docs.rs`)
  writes:
  - `actions.json`: every `ActionSpec` from an embedded host with in-memory
    secrets, sorted by id (the same data as `dispatch actions list --json`).
  - `cli.json`: the clap tree from `Cli::command()`, walked without building
    it, so global flags appear once on the root and clap's own
    `--help`/`--version` are left out. Hidden commands and args are skipped.
  - `schemas/{manifest,request,environment,local}.json`: the deserialize
    schemas of the core model types, with `$id`
    `https://dispatche.rs/schema/<name>.json` and the file pattern in
    `x-dispatcher-file`.
  The output is deterministic (sorted keys, pretty, newline-terminated, no
  paths or timestamps). `scripts/docs-export.sh` writes it to
  `site/generated/`, which is committed.
- **Pages are generated at build time.** `site/scripts/gen-reference.ts`
  (run by `pnpm gen`, before `dev`, `build` and `typecheck`) turns the JSON
  into one page per action (side effect, field tables built from the schema,
  a `dispatch call` example, the raw schemas), one page per top-level CLI
  command plus a `dispatch` overview, and one page per workspace file. It
  copies the schemas to `public/schema/`, so editors can use
  `#:schema https://dispatche.rs/schema/request.json`. Generated pages and
  `public/schema/` are gitignored.
- **Drift check.** `.github/workflows/site.yml` reruns the export and fails
  if `site/generated/` changed, then typechecks and builds the site. When it
  fails, run `scripts/docs-export.sh` and commit. Weak doc comments on
  actions, schema fields and clap args show up directly on the site, so
  write them for users.
- **Design.** Dark first: a near-black page (`#0A0B0D`), raised panels,
  1px hairlines, Geist and Geist Mono (self-hosted via `@fontsource-variable`),
  very large medium-weight headlines with tight tracking. Signal yellow
  (`#F2B705`) is the only accent and stays small (logo lamp, status dots,
  focus rings, active markers). Cobalt appears only in the mark on light
  backgrounds and in one blurred cobalt-to-violet gradient behind the product
  screenshot. Docs have a light mode built from the same tokens; dark is the
  default unless the reader picks light (`ThemeProvider` override). Tokens
  live in `site/src/styles/tokens.css` and are mapped onto Starlight's
  variables in `starlight.css`. No component library and no Tailwind; docs
  pages ship only Starlight's own scripts. The landing page
  (`src/pages/index.astro`) has one inline script that sends a yellow dot
  along the registry diagram once, skipped under `prefers-reduced-motion`.
  The install page (`src/pages/install/`) shares its look and has one small
  script, the copy buttons of `src/components/Command.astro`.
  The logo (the "Signal d" mark from `brand/` and the wordmark as live text)
  is referenced only from `src/components/Logo.astro`. Favicons, the
  apple-touch icon and `site.webmanifest` are copies of `brand/` files in
  `site/public/`.
- **Build cache.** Astro caches rendered content between local builds, and
  generated pages whose Markdown didn't change can keep a stale Expressive
  Code stylesheet link after a config change. Delete `site/.astro` and
  `site/node_modules/.astro` if code blocks lose their styling locally; CI
  always builds clean.
- **Privacy policy.** `/privacy/` is a Starlight page
  (`src/content/docs/privacy.md`, not in the sidebar), linked from the
  landing and install footers. The Chrome Web Store listing points at it.
  It states that nothing is sent to the project (no telemetry, analytics,
  crash reports or update checks: verified in the code when written) and
  what goes where (requests, the agent's model provider, MCP servers);
  update it with any change that adds a network call or new stored data.
- **Status text** (landing page, introduction) lives in
  `site/src/data/status.json`. Update it there when a milestone moves.
- **Pull request CI.** GitHub runs no `pull_request` workflows while a pull
  request has merge conflicts with its base, so a branch that has drifted
  from its base shows no checks at all. Merge the base in to get CI back.
- **Demo API** (issue #32). The same Worker serves a public demo API under
  `https://dispatche.rs/demo/api/` (`site/worker/demo.ts`, data in
  `demo-data.ts`, OpenAPI 3.1 in `demo-openapi.ts`, guide at `/demo-api/`),
  so the quickstart's first command (`dispatch get dispatche.rs/demo/api/users`)
  works for everyone and `dispatch init --example` has something to target.
  - Endpoints: users and todos CRUD with pagination (`page`, `per_page`,
    `X-Total-Count`, `Link`) and filters, `POST /auth/login` (public demo
    account `demo@dispatche.rs` / `dispatcher`) returning a JWT-shaped
    bearer token, `GET /me`, a cookie login (`/session/login`,
    `/session/me`, also an HTML form so a browser can get the cookie for
    cookie sync), `/slow?ms=`, `/status/:code`, `/echo`, `/redirect/:n`,
    `/gzip` (`Content-Encoding: gzip` with workerd's `encodeBody: "manual"`)
    and `/openapi.json`. A route table drives the router, the index and the
    405 `Allow` header; a test checks that the OpenAPI paths match it.
  - **No storage, on purpose.** No KV, D1 or Durable Objects: nothing to
    pay for, fill up, leak or clean. Users and todos are generated from a
    fixed seed (mulberry32), identical in every isolate. Writes validate and
    answer realistically but never persist (`X-Demo-Persisted: false`). The
    token and session cookie are deterministic HMACs of fixed data, so the
    sample workspace can keep them as variables (there is no
    response-to-variable chaining yet).
  - **Limits.** Request bodies up to 64 KiB (413; checked on
    `Content-Length` and while streaming), `per_page` up to 100, `/slow` up
    to 5 s, `/redirect` up to 10, `/status` 200 to 599, so every response
    stays small (a test caps them under 64 KiB). The Workers rate-limiting
    binding `DEMO_RATE_LIMITER` (120 requests a minute per
    `CF-Connecting-IP`, `ratelimits` in `wrangler.jsonc`) answers 429; it is
    not storage, and the code works without it (tests, other hosts).
  - Errors are always `{ "error": { code, message, details? } }`. `GET`
    and `HEAD` get `Access-Control-Allow-Origin: *` and preflights allow
    `GET` with `Authorization`; writes get no CORS headers. Everything is
    `Cache-Control: no-store`. `/echo` masks credentials (`Authorization`
    keeps its scheme, cookie values, headers named like token, secret,
    password, API key or session) and drops client addresses and `cf-*`.
  - Tests: `site/worker/demo.test.ts` (node --test) covers every endpoint
    and limit through the Worker's `fetch`.
- **Deployment.** `site/wrangler.jsonc` deploys `site/dist/` as the Worker
  `dispatche-rs`: static assets plus Worker code (`site/worker/index.ts`)
  that runs only for `/install`, `/install/` and the demo API (`/demo/api`,
  `/demo/api/*`; `assets.run_worker_first`). `/install` needs it because
  static assets alone can't negotiate.
  A request whose `Accept` contains `text/html` (a browser) gets the install
  page (`src/pages/install/`, built to `/install/index.html`); anything else
  (curl, wget) gets `public/install.sh` as `text/plain`, both with
  `Vary: Accept`. So `curl -fsSL https://dispatche.rs/install | sh` and the
  page share one URL; `/install.sh` is a plain asset. Every other path
  outside `/demo/api` never invokes the Worker. Its tests (`pnpm test`, a fake `ASSETS` binding) run
  in `site.yml`; the module may export only `default` and types, since
  workerd treats other named exports as entrypoints. Unknown paths serve
  `404.html` with a 404 status. `site/public/_headers` caches `/_astro/*`
  for a year (`immutable`, the file names are content hashes) and
  `/schema/*` for five minutes, with CORS open so editors can fetch the
  schemas. The `deploy` job in `site.yml` runs on pushes to `main` when the
  site build ran, and on a manual `workflow_dispatch` from `main`; it
  skips with a notice unless both secrets below exist. One-time setup, in
  the Cloudflare dashboard and the GitHub repository settings:
  1. Cloudflare dashboard, My Profile, API Tokens: create a token from the
     "Edit Cloudflare Workers" template, scoped to the account that will host
     the site (and the `dispatche.rs` zone).
  2. GitHub, Settings, Secrets and variables, Actions: add
     `CLOUDFLARE_API_TOKEN` (the token) and `CLOUDFLARE_ACCOUNT_ID` (shown on
     the account's Workers overview page).
  3. Push to `main` (or re-run the workflow) so the first deploy creates the
     `dispatche-rs` Worker.
  4. Cloudflare dashboard, Workers & Pages, `dispatche-rs`, Settings, Domains
     & Routes: add the custom domain `dispatche.rs` (the zone must be on the
     same account; Cloudflare creates the DNS record and certificate).
     Optionally add `www.dispatche.rs` and redirect it to the apex.
  To deploy by hand instead: `cd site && pnpm build && pnpm run deploy`
  (after `npx wrangler login`).

## 13. Distribution

Releases are built by `.github/workflows/release.yml` from a `v*` tag; the
checklist and every secret are in `docs/releasing.md`.

- **Versioning: release-plz, squash merges, PR-title lint.** PRs are
  squash-merged, so each PR is one commit on `main` whose message is the PR
  title, and `pr-title.yml` requires that title to be a Conventional Commit.
  release-plz (`release-plz.toml`, `release-plz.yml`) reads those commits,
  keeps one `chore: release vX.Y.Z` PR open with the bumped
  `[workspace.package] version` and a new root `CHANGELOG.md` section, and
  pushes the `v<version>` tag when it is merged. A release is therefore a
  reviewed PR, the version and changelog can't drift from the history, and
  branch commits stay free-form. Linting only the title (not every commit)
  is what squash merging makes possible.
  - Nothing is published to crates.io, so release-plz runs `git_only`
    (the last version is the last `v*` tag) with semver checks off. All
    crates share one version (one group), one tag and one changelog, written
    for `dispatcher-cli` with every crate's commits included.
  - release-plz creates no GitHub Release; release.yml does, with the
    assets and the changelog section as notes. The tag is pushed with a
    token (`RELEASE_PLZ_TOKEN`), because a tag pushed with `GITHUB_TOKEN`
    starts no workflow.
  - It replaces bumping, editing the changelog and tagging by hand, which
    made every release a manual chore and let `CHANGELOG.md` drift from the
    history. The hand-written milestone notes stay, under 0.1.0.

- **What ships.**
  - macOS: one universal (arm64 + x86_64) `Dispatcher.app` in a signed,
    notarized DMG, and `dispatch` tarballs per architecture.
  - Linux: `dispatch` tarballs for x86_64 and aarch64 (gnu, built on Ubuntu
    22.04 for glibc 2.35+). No Linux app package yet.
  - Homebrew, from the `windlass-rs/homebrew-tap` repository: the cask
    `dispatcher` (the app, and `dispatch` linked onto PATH) and the formula
    `dispatch` (the CLI alone, macOS and Linux). Templates live in
    `packaging/homebrew/`; the release workflow renders and pushes them for
    stable, signed releases.
- **One bundle, both binaries.** `Dispatcher.app/Contents/MacOS/` holds
  `dispatcher-app` (the `CFBundleExecutable`) and `dispatch` side by side.
  The app already looks for a sibling `dispatch` to start the daemon
  (`find_dispatch` in `dispatcher-app/src/api.rs`), so a DMG install needs no
  separate CLI, and the app and the daemon it starts are always the same
  version. The cask links the inner `dispatch` onto PATH (`binary` stanza);
  the formula is for machines without the app. Both provide `bin/dispatch`,
  so the cask conflicts with the formula.
- **Our own script, not cargo-bundle or cargo-packager.**
  `scripts/bundle-mac.sh` is plain bash over `cargo`, `lipo`, `codesign`,
  `xcrun notarytool`/`stapler` and `hdiutil`, all part of Xcode's command line
  tools. cargo-bundle can't put a second binary in `Contents/MacOS/`, sign
  inside-out or notarize, and both tools would add a dependency whose
  behaviour we'd have to work around for exactly those steps. Zed, the
  reference GPUI app, uses cargo-bundle only for the initial layout and does
  the rest (its `cli` binary next to the app's, signing, notarization, the
  DMG) in its own `script/bundle-mac`; we write the few lines of layout
  ourselves too. `create-dmg` is used
  for a laid-out Finder window when installed, never required.
- **Signing.** Developer ID with the hardened runtime and a secure
  timestamp, inner binary first, then the bundle. `dispatch` is signed with
  the identifier `rs.dispatche.dispatch` (the app is `rs.dispatche.Dispatcher`)
  so its designated requirement, and with it the login-keychain access the
  daemon was granted, stays the same across updates. The entitlements file
  (`packaging/macos/entitlements.plist`) is empty on purpose: no JIT, no
  third-party libraries, no sandbox; it lists every exception considered and
  why it was left out. Without a signing identity the script signs ad-hoc,
  which runs locally only. Notarization submits the app and the bare CLI
  binaries in one zip, staples the app, then notarizes and staples the DMG.
  `LSMinimumSystemVersion` is 10.15.7, GPUI's floor (as Zed's).
- **Stable executable paths.** `dispatch browser install` writes the path of
  `dispatch` into the native-messaging host, and `dispatch mcp config` into an
  MCP client's config. Under Homebrew the running binary resolves into
  `<prefix>/Cellar/dispatch/<version>/`, which `brew upgrade` deletes, so both
  go through `dispatcher-cli/src/stable_exe.rs`: a Cellar path becomes the
  `<prefix>/bin/dispatch` link when that link resolves to the same binary
  (the Cellar's own prefix first, then `$HOMEBREW_PREFIX`, `/opt/homebrew`,
  `/usr/local`, `/home/linuxbrew/.linuxbrew`). Every other path, including
  `Dispatcher.app/Contents/MacOS/dispatch` (where the cask's link resolves
  to, and which survives cask upgrades), is kept as is.
- **Install script.** `site/public/install.sh` (POSIX `sh`, for
  `curl -fsSL https://dispatche.rs/install | sh`) installs the `dispatch`
  tarball for the machine's target into `~/.local/bin` (or `--dir`), never
  with sudo. It finds the latest version from the redirect of
  `releases/latest` rather than the GitHub API (no rate limit), verifies the
  tarball's `.sha256`, and prints a PATH line for the user's shell. Its body
  runs from a `main` call on the last line, so a truncated download runs
  nothing. `DISPATCH_DOWNLOAD_BASE` points it at a mirror or a local test
  server. It depends on the asset names above (`docs/releasing.md`). The
  app itself is installed with the cask or the DMG.
- **Browser extension.** Each release builds the Chrome Web Store zip
  (`pnpm build:store --version <version>`, no manifest `key`) and attaches
  it with its `.sha256`. With the `CWS_*` secrets, stable releases are
  uploaded and submitted for review through the Chrome Web Store API v2
  (the `chrome-web-store` job; skipped with a notice otherwise). The
  first version is submitted by hand, because the API can't create an
  item; its id (`cjggagjjhddnbcmflnhbbcfefbmchclf`) is
  `STORE_EXTENSION_ID` (§8c).
- **Publishing rules.** Stable tags publish the release and update the tap
  (the tap points at download URLs, which 404 while a release is a draft).
  Prerelease tags (`-rc.1`, …) publish a GitHub prerelease and leave the tap
  alone. A build without signing secrets is ad-hoc signed, stays a draft with
  a warning and doesn't touch the tap.

## 14. Parked features

**Decision (December 2026, #59):** Dispatcher is the API tool your coding
agent uses: not another agent, and not a scraping tool. Three features that
pull away from that are **parked**: hidden and off by default, kept in the
tree and tested, but no longer on the main path of the CLI, the app, MCP or
the docs. A later issue deletes what stays unused. Nothing here is gated
behind payment (§10); each is one switch away.

| Feature | Off by default because | How it is parked | Turn it on |
|---|---|---|---|
| Agent browsing over CDP (§8d) | Playwright MCP and Chrome DevTools MCP already drive browsers, better | `dispatcher_browser::register` skips the agent browsing actions (`AGENT_BROWSING_ACTIONS`: `browser.session.*`, `navigate`, `snapshot`, `click`, `type`, `screenshot`, `wait_for`, `eval`, `page_auth.allow`), so no MCP group, `actions list`, palette or reference lists them. The CLI subcommands are hidden from help and say how to turn it on. | `agent_browsing = true` in `browser.toml`, or `DISPATCHER_AGENT_BROWSING=1`; read when the host is built (restart the daemon) |
| The built-in agent (§8b) | Developers already have Claude Code, Codex or Grok Build; Dispatcher serves them | The app hides the agent panel, its toolbar button, ⌘I, its palette entries and Settings' "Built-in agent" section. `dispatch agent` still works but is hidden from the top-level help and the CLI reference; `dispatch setup` no longer offers its login. The `agent.*` actions stay registered (never offered over MCP, §8b) but are left out of the generated reference. | App: Settings → Advanced → "Show built-in agent" (`show_agent` in `app.json`). CLI: `dispatch agent` as before |
| Impersonated TLS (§6) | BoringSSL from source put cmake, libclang and ~20 s of build into every build for a niche, sensitive mode | `impersonate` is a non-default cargo feature of the CLI and app (forwarded to host and http). Release builds (`scripts/bundle-mac.sh`, `release.yml`) leave it out. Without it, `mode = "impersonated"` fails with `unsupported`: "this build of Dispatcher was compiled without impersonation; rebuild with --features impersonate" (`Transports::set_unavailable`). | `cargo build --features impersonate` (needs cmake, a C/C++ compiler, perl, libclang) |

Reasons for the shape:

- **Hidden, not removed.** The code is recent, tested and cheap to keep for a
  release; removing it is easy to do later and hard to undo. Parking makes
  the main path honest now.
- **Agent browsing is a runtime flag, not a cargo feature.** It adds no
  dependencies (the CDP client is our own code over a pipe), so a feature
  would save nothing in binary size or build time, and a build-only switch
  would mean a rebuild to try it. The CDP session plumbing (`CdpSessions`,
  the in-page fallback, `cdp:` capture sources) stays compiled and is inert
  with no sessions. `browser.page_auth.revoke` stays registered so a domain
  allowed earlier can always be cleaned up.
- **Impersonation is a cargo feature, not a flag.** Its cost is the build
  (BoringSSL, cmake, libclang), so only a cargo feature removes it. CI keeps
  one job (`clippy + test (impersonate)`, Linux) that builds and tests
  `dispatcher-http`, `dispatcher-host` and `dispatcher-cli` with it, so it
  doesn't rot; the default jobs, the reference drift check and the release
  builds no longer install cmake or libclang. The per-domain consent
  (`browser.impersonate.allow`) stays registered in every build: it is only
  a `browser.toml` entry.
- **The built-in agent's switch is the app's own preference**, not an action:
  it changes what one app window draws, like the panel's open state, and
  agents, MCP and the CLI are unaffected.

## 15. Windlass: the shared kernel

**Decision (December 2026):** the product-neutral machinery of Dispatcher is
extracted into a kernel, **Windlass** (crates `windlass-*`), so more
local-first, agent-ready apps can be built on it. The first is a database
client, Quarry. Plan and waves: `docs/plans/windlass.md`.

- **What the kernel is:** the action registry with approvals, audit, jobs,
  redaction and events; secrets; entitlements; comment-preserving TOML
  writes; and, from wave 2 on, the daemon protocol and lifecycle, the MCP
  server and client, the policy rule engine and a GPUI app shell.
- **What it isn't:** anything about HTTP, requests, hosts or browsers. That
  stays in `dispatcher-*`. No `windlass-*` crate names a product; product
  values come in through an `AppIdentity`.
- **Extracted from two users.** Quarry is built while the kernel is
  extracted, so each kernel API has two callers before it's called stable.
- **Dispatcher doesn't change for its users.** Files, paths, env vars,
  keychain entries, action ids, CLI and MCP tool names stay the same. Moves
  keep the old paths working through re-exports until callers migrate.
- **Monorepo first.** The kernel lives under `crates/windlass-*` here until
  its API settles. Then it moves to its own repository and is published to
  crates.io.
- **Licensing:** MIT OR Apache-2.0, like the rest. §10 is unchanged.
- **`windlass-core` (W1-A, as built).** Seams cut:
  - *Approval target:* the kernel's `ApprovalTarget` carries the product's
    typed value (handlers get it back with `ActionContext::approved_target`)
    and its JSON in field order, shown in `ApprovalContext` under the
    target's own key. The product's `ApprovalPolicy::check_with_target` was
    the resolver; it returns the kernel's `TargetCheck` (W2-B added
    per-action resolvers, below). Dispatcher's
    `RequestTarget` is a target under `"request"`, so events, prompts and
    audit lines are unchanged.
  - *Policy services:* `ApprovalPolicy::shared_services` replaces
    `policy_service`; the builder installs each missing one.
  - *Events:* the kernel's `Event` holds its own variants; a product's bus
    item type is anything `From<windlass_core::events::Event>`
    (`EventBus<E>`), and kernel code emits through `EventSink`. Dispatcher's
    flat `Event` repeats the kernel variants; `tests/event_json.rs` pins
    the JSON of every variant.
  - *Words:* `Product` constants supply approval texts; caller labels and
    input redaction are `Product` hooks.
  - *Forwarded secret variables:* `Product::SECRET_ENV_PREFIX`
    (`DISPATCHER_SECRET_`) limits what a client's `CallerSecretEnv` holds:
    the protocol server filters it off the wire
    (`CallerSecretEnvExt::dispatcher_only`) and the registry filters it
    again before any handler (`tests/caller_env.rs`).
  - Left in `dispatcher-core`: `store.rs` (its layout is Dispatcher's
    workspace: `dispatcher.toml`, `requests/`), `mask.rs` (HTTP headers),
    `policy/` (split in W2-B, below).
- **`windlass-protocol`, `windlass-daemon`, `windlass-mcp` (W2-A, as
  built).** Each `dispatcher-*` crate became thin: Dispatcher's values plus
  re-exports at the old paths.
  - *Protocol:* `Backend` has an associated `Event` (any `WireEvent`:
    serde, `Clone`, `Send`, `Sync`); `Client<E>`, `Checked<E>`,
    `EventStream<E>` and `RegistryBackend<P>` follow it.
    `dispatcher_protocol::Backend` is a trait alias
    (`windlass_protocol::Backend<Event = Event>`, blanket-implemented), so
    `dyn Backend` keeps compiling; implementations write
    `impl windlass_protocol::Backend for X { type Event = Event; .. }`.
    `AppIdentity` gained `release_build`; `socket_path_from` exposes the
    path computation for tests.
  - *Daemon:* `windlass_daemon::run(config, app)` drives the lifecycle;
    the product's `DaemonApp` gives its registry and backend and hooks
    `start` (before the socket binds), `spawn_tasks`, `busy`, `pinned` and
    `stop`. Dispatcher's watcher stays in `dispatcher-daemon`: it reloads
    Dispatcher's workspace files, nothing generic. The MCP HTTP token file
    helpers moved to `windlass_mcp::http_token` in round 2 (below).
  - *MCP:* `McpServer<E>` and the backend providers are generic over the
    event type and read kernel events with `windlass_protocol::kernel_event`
    (the JSON decides: product event types repeat the kernel's variants).
    `McpIdentity` and `ClientConfigLocation` folded into `AppIdentity`; the
    approval hint is an `McpProduct` field. A shared action whose schema
    text names something product-specific registers with
    `RegistryBuilder::register_adjusted` (`mcp.servers`' config path).
- **Batteries: secret stores, file audit, CLI helpers (quarry-friction
  F12–F14, F16, as built).** What every app needed and Quarry had copied:
  - *Secrets:* `SecretKey.environment` became `scope`;
    `windlass_core::secrets::EnvSecretStore<P>` reads
    `P::SECRET_ENV_PREFIX` (`secret_var_name` is the naming rule);
    `windlass-keychain` holds the OS keychain store, given the service
    prefix (`AppIdentity::keychain_service`), and `secret_chain`.
    Dispatcher's `EnvSecretStore` is an alias, its keychain store the
    kernel's with `dispatcher`: item names and variables are unchanged
    (pinned in `dispatcher-host/tests/keychain.rs`).
  - *Audit:* `windlass_core::file_audit::FileAudit` (builder: size limit,
    kept files, filter, redactor for every action and per action, thread
    name), the path from `AppIdentity::audit_path`. Rotation shifts `.1` to
    `.keep`. Dispatcher's `FileAudit` wraps it with its own filter and
    settings; lines are byte-identical (`lines_are_pinned`).
  - *CLI:* `windlass-cli` (no clap): `AgentDetector` (harness variables
    plus `<PREFIX>_CALLER`), `Code`/`Exit`/`code_of`/`code_for`,
    `is_unanswerable::<P>` and the unanswerable flag, `refuse_for_agent` /
    `user_only`. `dispatcher-cli` keeps `DISPATCHER_CALLER`,
    `DETECTION_VARS` and its messages (a test checks they equal the
    kernel's for `DISPATCHER`).
  - *Shared sinks:* `RegistryBuilder::shared_policy` / `shared_audit` take
    an `Arc<dyn …>`; the host's `SharedPolicy`/`SharedAudit` newtypes are
    gone.
- **The policy engine (W2-B, as built).** Seam S5 is cut.
  - *Engine:* `windlass_core::policy` holds the generic half of
    Dispatcher's policy: `PolicyEngine<R: Rule>` with the product's fixed
    and built-in rules, the user's file (reloaded on change, last good
    rules kept on a parse error), workspace files that only tighten (an
    invalid one asks for everything), first match wins, `explain` traces,
    and `add_rule`/`remove_rule` through `toml_edit`. `RuleDecision`,
    `RuleSource`, `EffectMatch`, `Evaluation`, `TraceStep`, `Explanation`,
    `PolicySettings`, `PolicyFileError` and the caller patterns
    (`any-agent`, `agent-cli:<harness>`, ...) moved with it; their serde
    and schema output is unchanged.
  - *Pluggable conditions:* a product's rule type implements `Rule`: it
    lends the kernel its common fields (`RuleHead`: id, note, caller,
    action, effect, decision, `allow_session`) and returns its own
    conditions as `Condition<Target>`s, each checked against the resolved
    target with a "why not" for traces. The product owns the type, so its
    file format and published schema stay its own. Dispatcher's
    `PolicyRule` supplies `method`, `host` and `env`.
  - *Resolvers:* `TargetResolver` per action, async, with a
    `ResolveContext` (services minus the secret store); policies decide
    with `ApprovalPolicy::decide` and may bring resolvers
    (`ApprovalPolicy::resolvers`). `check_with_target` remains the
    compatibility path (Quarry still uses it).
  - *Per-call effects:* `ApprovalTarget::with_effect`; the registry gives
    the policy and the audit the stronger of declared and per-call.
  - *Invocation ids* (§4) and *one way to ask*: `Ask` with constructors,
    `Decision::into_ask`, `ApprovalBroker::ask_for(AskFor { caller,
    action, input, invocation }, ask, cancel)`; the earlier variants and
    broker methods are thin wrappers.
  - *Wire changes (additive):* an optional `invocation_id` on
    `PendingApproval` (and `approval.list`'s schema), on the
    `action_completed`, `action_failed`, `approval_requested` and
    `approval_resolved` events; optional `effect` and `invocation_id` on
    audit records.
  - *Guard:* `dispatcher-core/tests/policy_snapshot.rs` pins every
    `policy.test` explanation, `policy.rules` listing, rule and file
    error, prompt, grant scope and approval context byte for byte.
- **Round 2: what Quarry still copied (quarry-friction F19–F26, as
  built).** Dispatcher's output, exit codes, MCP tool lists and schemas,
  docs export, policy snapshot and audit are unchanged; the `dispatcher-*`
  modules are thin wrappers that keep their old paths and names.
  - *Approval actions:* `windlass_core::action::approval_actions` holds
    `approval.list|respond|grants|revoke`, generic over the product,
    registered with `register_approval_actions(_adjusted)`. The registry
    denies `approval.*` to every caller that doesn't act for the user,
    whatever the policy said ("<caller> cannot run <id>: approvals are
    answered by the user only"); Dispatcher's fixed rule still denies
    first, with its own words. Dispatcher registers them with its schema
    mirrors (`approval_schema.rs`), so `actions.json` is unchanged.
    `Product::NO_BROKER_MESSAGE` is their error without a broker.
  - *CLI daemon wiring:* `windlass-cli` takes a `CliApp` (identity, binary
    name, handshake name, stable-exe hook, and the texts that name the
    product's app: approvals-not-running, the two unanswerable-approval
    endings, the waiting notice). `spawn` (spawn, connect,
    `connect_or_start(_as)`, `check_build`), `backend` (`BackendMode`,
    `BusyDaemon`, `open_backend::<P>` with the product's embedded host as
    a closure, `ForwardSecretEnv`, `outcome_message`), `agent_backend`
    (`AgentCliBackend<P>`), `daemon` (`start`, `stop`, `restart`,
    `status`, `IdleTimeout`, `test_exit_gate`), `approvals`
    (`ApprovalsCommand` list/watch/allow/deny/grants/revoke, Rex split) and
    `console` (the prompt). `daemon run` stays the product's: it builds
    the host. `windlass_protocol::Backend` is implemented for `Arc<B>`, so
    a kernel `DynBackend<E>` sits behind `dispatcher_protocol::Backend`.
  - *MCP client configs:* `windlass_cli::mcp_config` (snippets for
    claude-code, codex, grok, cursor, vscode, claude-desktop; `plan_apply`
    with the diff-then-merge or `claude mcp add`), `windlass_cli::edit`
    (the JSON/TOML editor) and `windlass_cli::harness` (the table,
    detection, `found_line`). The server name is the identity's
    `mcp_server_name`; tool groups arrive as text.
  - *Client root (additive wire field):* `ClientInfo::root`
    (`with_root`), omitted when unset and ignored by older daemons. The
    server attaches it to every invocation of the connection
    (`Invocation::client_root`); handlers read
    `ActionContext::client_root`, resolvers `ResolveContext::client_root`.
  - *Hidden arguments by pattern:* `ToolCatalog::hidden_arguments` matches
    tools with `glob_matches` (`("*", "workspace")`).
  - *No-responder timeout:* `ApprovalBroker::set_no_responder_timeout`
    (on a shared broker), `windlass_daemon::DaemonConfig::no_responder_timeout`,
    and `<PREFIX>_TEST_NO_RESPONDER_MS` in debug builds.
  - *MCP HTTP token:* `windlass_mcp::http_token` (`McpHttpConfig`,
    `mcp_token_path`, `load_or_create_token`, `read_token`, `bind`).
  - *Known roots:* `windlass_core::known_roots::KnownRoots`, `(canonical
    root, id)` pairs in a JSON file outside every root
    (`AppIdentity::known_roots_path`: `$<PREFIX>_KNOWN_ROOTS`, else
    `<config dir>/<config dir name>/known-roots.json`). `file` re-reads it
    on every call (a daemon sees the CLI's additions); `cached_file` reads
    it once. `add` refuses agents; `check_caller` is the policy helper
    (user clients pass, agents need location and id to match). Dispatcher's
    `KnownWorkspaces` is a `cached_file` over its own
    `known-workspaces.json`, byte-identical.
- **App runtime (wave 3, example-friction E7–E16, quarry-friction
  F29–F32, as built).** An app's CLI, daemon and MCP glue is the kernel's;
  the app writes its domain commands and one `AppRuntime`.
  - *Client roots everywhere:* `windlass_cli::backend::open_backend_at`
    names the command's workspace as the connection's client root
    (`CliApp::client_info_at`); `RegistryBackend::with_client_root` gives
    in-process invocations the same root; over MCP HTTP, `?root=` on the
    endpoint URL (percent-encoded, absolute) is each call's root. Actions
    read `cx.client_root()` (after an input's own field), so the
    `workspace`-filling backend wrappers are gone. A root is only a
    default: the app's policy checks it like any root (known roots).
  - *No panic outside a runtime:* `RegistryBackend::try_tokio` returns
    `NoRuntime`; `RegistryBackend::tokio` never panics (it spawns each job
    on the runtime current then, or on a thread of its own). A daemon that
    fails to start logs why, and `connect_or_start` adds the log's last
    `error:` line to "the daemon exited before it was ready".
  - *Standard daemon:* `windlass_daemon::RegistryApp` (a `DaemonApp` over a
    registry; with `mcp-http`, `with_mcp_http` binds the endpoint before
    the socket and pins the daemon) and `windlass_cli::daemon::run_foreground`
    (runtime, logging, the replaceable rule, `--idle-timeout`, the exit
    gate, MCP over HTTP turning the idle timeout off).
  - *MCP stdio proxy:* `windlass_cli::mcp::{connect, serve_stdio}` (feature
    `mcp`): one daemon connection per MCP client, kind `mcp`, reconnecting,
    with the client root and forwarded secret variables. `PerClientBackend`
    drops a connection on `windlass_protocol::is_connection_error` (every
    protocol error but an action's carries `details.daemon`: `unreachable`,
    `lost` or `failed`), not on a `daemon:` message prefix.
  - *Standard commands:* feature `clap`, `windlass_cli::commands`:
    `GlobalArgs` (`--json`, `--daemon`, `--no-daemon`, `--socket`, `-v`; no
    argument group, so an app's own sits beside it) and `StandardCommand`
    (`actions list`, `call`, `daemon run|start|stop|restart|status`,
    `approvals ...`, `policy rules|test`, `mcp [config]`, `setup`, `completions`), flattened
    into the app's parser. `commands::parse` fills in the program name,
    display name, env prefix, tool groups (`--tools` is checked against
    them) and MCP HTTP address; `commands::open` is a domain command's
    backend. `policy rules|test` print the kernel's `policy.*` actions
    (Quarry's own `policy` command is gone).
  - *`main`:* `windlass_cli::run_main` prints `<error_prefix><error>`,
    maps errors to exit codes (`Exit::from(ActionError)`,
    `code_for_error`), exits 3 after an unanswerable approval and flushes
    the process's audit log (`windlass_cli::audit`). `FileAudit` also
    flushes when dropped.
  - *Paths:* `AppIdentity::config_file`, `state_file`, `policy_path`
    (`<PREFIX>_POLICY_FILE`) and `audit_log_path` (`<PREFIX>_AUDIT_LOG`).
  - *Wrappers:* `windlass_protocol::MapInvocation` changes invocations and
    forwards the rest. `AgentCliBackend` treats an in-process
    `approval_required` as unanswerable: same code (the audit log keeps
    it), the advice added, exit 3.
  - *Texts:* `windlass_core::cli_product_texts!` derives a CLI app's
    `Product` texts from its program name, as `CliApp` derives its own.
  - *Known roots:* `cached_file` writes take the same `<file>.lock` as
    `file` and merge what other processes wrote, keeping this process's
    view in memory.
  - Dispatcher keeps its own CLI, daemon and MCP proxy (its output and
    messages are pinned); it gets the kernel fixes (locking, the protocol's
    error details) without code changes.
- **Wave 3, policy ergonomics: app policies are declarative
  (example-friction E1–E6, as built).** An app's policy is its domain only:
  its rule conditions, its target and resolver, its rules as TOML, and the
  words it says differently.
  - *Rule types:* `windlass_core::policy_rule!` declares the struct with
    the kernel's fields (`id`, `note`, `caller`, `action`, `effect`, the
    app's fields, `decision`, `allow_session`), their serde defaults, its
    schema and `RuleFields` (`new`, `head`, `set_id`, `set_note`, split
    out of `Rule`). A declarative macro rather than `#[serde(flatten)]` or
    a generic `Rule<C>`: the rule needs `deny_unknown_fields`, which
    flatten breaks, and a hand-written deserializer would lose the TOML
    error positions and the "expected one of" list. Dispatcher keeps its
    hand-written `PolicyRule` (and `RuleFields` impl) because its kernel
    fields carry Dispatcher's own docs, which `actions.json` publishes.
  - *Conditions, declared once:* `Condition` gained `describe` (the words
    rule listings show) and `explain` (an optional "why it matched" that
    becomes the evaluation's reason, ahead of the rule's note: which
    workspace isn't approved and how to approve it). `Rule::describe_conditions`
    defaults to the conditions' `describe`, and `Rule::write_conditions` to
    every non-kernel key the rule serializes to (`KERNEL_KEYS`), in field
    order. Dispatcher uses both defaults; its snapshot is unchanged.
    `OneOrMany` (a string or a list) is the kernel's; Dispatcher keeps its
    own copy for its schema docs.
  - *The adapter:* `EnginePolicy<R>` is the engine as an `ApprovalPolicy`:
    the subject from the call and its resolved target, deny as "<caller>
    cannot run <action>: <reason>", ask with a sanitized prompt (900
    chars), "Allow for session" covering the action (`allow_session =
    false`: never), the `ApprovalContext` (rule, sanitized reason, the
    handed-off target), resolvers installed per action (the user's own
    clients' calls aren't resolved) and the engine plus the policy shared
    as services. `PolicyHooks<R>` carries the app's words: `prompt`,
    `reason`, `grant_key` (a session grant per key) and `hand_off` (what
    the handler gets and approvals show). `PolicyEngine::from_rule_files`
    loads the shipped fixed and built-in TOML.
  - *Per-item visibility:* `PolicyEngine::allows` and `visible(caller,
    action, effect, items, target)`: a listing keeps the items the rules
    wouldn't deny the read action on (notes' `note.list` and
    `note.search` filter with `note.get`).
  - *Standard actions:* `windlass_core::policy::actions` holds
    `policy.rules` and `policy.test`, generic over the rule type, added by
    `register_policy_actions::<P, R>`. `policy.test` resolves the call with
    the policy's own resolver and decides with `EnginePolicy::verdict`, so
    it explains exactly what an agent would get; it reads titles and side
    effects from `ActionCatalog`, a service every built registry now has.
    Apps deny `policy.*` to agents in their fixed rules. Dispatcher keeps
    its own `policy.*` actions (their output is pinned and has more
    fields).
  - *Services in resolvers:* `ResolveContext::service` returns
    `Result<Arc<T>, ActionError>` like `ActionContext::service` (an
    `internal` error naming the type); `ResolveContext::new` is public for
    actions that resolve on someone else's behalf.
app ─> windlass-ui ─> windlass-core
