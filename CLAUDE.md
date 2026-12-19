# Dispatcher: notes for Claude sessions

Dispatcher is an AI-native, local-first developer workbench (HTTP client + browser bridge, usable by AI agents through actions and MCP), written in Rust with GPUI. Read `ARCHITECTURE.md` before changing anything structural; update it in the same commit when a decision changes.

## Commands

```sh
cargo fmt --all                                            # format
cargo clippy --workspace --all-targets -- -D warnings      # lint (also our "typecheck")
cargo test --workspace                                     # tests (default features: no impersonate)
cargo test -p dispatcher-http -p dispatcher-host -p dispatcher-cli --features dispatcher-cli/impersonate  # the parked impersonate feature (needs cmake; CI job `impersonate`)
cargo run -p dispatcher-cli --                             # status screen + next steps (binary name: dispatch)
cargo run -p dispatcher-cli -- get localhost:3000/users     # one-off request (post/put/patch/delete/head; send METHOD URL)
cargo run -p dispatcher-cli -- post :3000/users name=ada --json  # -d/-H/-q, httpie items, --json, --save ID
cargo run -p dispatcher-cli -- run <id|file|folder>... --env dev  # saved requests; `ls [FOLDER]` lists ids
cargo run -p dispatcher-cli -- help agents                  # the guide for coding agents (src/agents-guide.txt = README section)
cargo run -p dispatcher-cli -- run <id> --mode in-page [--browser-cookies]  # send modes (impersonated: only with --features impersonate)
cargo run -p dispatcher-cli -- init my-api                 # new workspace
cargo run -p dispatcher-cli -- actions list                # every action; `call <id> --input JSON` invokes one
cargo run -p dispatcher-cli -- daemon start|status|stop    # background daemon (--socket PATH for a private one)
cargo run -p dispatcher-cli -- daemon run -v               # daemon in the foreground, logging to stderr
cargo run -p dispatcher-cli -- daemon run --mcp-http       # ... also serving MCP over HTTP on 127.0.0.1:7377
cargo run -p dispatcher-cli -- mcp                         # MCP server on stdio (proxies to the daemon; --no-daemon embeds; --tools core,extra,browser,mcp-servers|all)
cargo run -p dispatcher-cli -- mcp config --client claude-code|codex|grok|cursor|vscode [--http] [--apply [--project] [--yes]]  # client config; --apply merges it (diff first)
cargo run -p dispatcher-cli -- skill install [--harness claude-code|codex|grok] [--project] [--agents-md] [--force]  # dispatch skill / AGENTS.md section (replaces only files it wrote)
cargo run -p dispatcher-cli -- setup [--yes|--print]           # detects harnesses, offers MCP config + skill
cargo run -p dispatcher-cli -- mcp add github -- npx -y @modelcontextprotocol/server-github  # external MCP server (mcp.toml)
cargo run -p dispatcher-cli -- mcp servers | reload       # external servers' status / reconnect (daemon)
cargo run -p dispatcher-cli -- agent "PROMPT"              # parked built-in agent (hidden from help), one turn (no prompt: REPL; `-`: stdin; --json); also login|logout|status, sessions | show <id>
DISPATCHER_AGENT_BROWSING=1 cargo run -p dispatcher-cli -- browser session start  # parked CDP agent browsing (or `agent_browsing = true` in browser.toml); then navigate / snapshot / click / type / screenshot / wait / eval
cargo run -p dispatcher-cli -- approvals [watch [--rex]|allow <id>|deny <id>|grants|revoke <id>]  # answer approvals (needs the daemon; --rex: a Rex split)
cargo run -p dispatcher-cli -- import curl|har ...        # import.curl / request.from_curl / import.har; `export curl <id>`: request.to_curl
cargo run -p dispatcher-cli -- browser status|install     # browser bridge (also domains, cookies, in-page, impersonate, agents, capture)
cargo run -p dispatcher-cli -- completions zsh|bash|fish   # also: open [WORKSPACE] (desktop app), setup (guided first run)
cargo run -p dispatcher-app                                # desktop app (uses or starts the daemon)
DISPATCHER_NO_DAEMON=1 cargo run -p dispatcher-app         # ... embedded host, interactive approvals
scripts/bundle-mac.sh --native-only                        # Dispatcher.app + DMG in target/bundle (ad-hoc signed; docs/releasing.md)
./scripts/docs-export.sh                                   # regenerate site/generated/ (CI fails if stale)
cd site && pnpm install && pnpm dev                        # website (dispatche.rs) at localhost:4321
cd site && pnpm typecheck && pnpm build                    # site checks; run before committing site changes
```

Run fmt, clippy and tests before every commit. Commits on a branch are small and focused, with an imperative subject line.

PRs are squash-merged, and the PR title is the commit on `main` that release-plz reads, so it must be a Conventional Commit (checked by `pr-title.yml`): `feat: add dispatch watch`, `fix(browser): keep cookies on reload`, `feat!: rename request.send's input`, or `docs`, `chore`, `refactor`, `perf`, `test`, `ci`, `build`. In 0.x, `feat` and `fix` bump the patch version and `!` the minor. Releases happen by merging release-plz's `chore: release vX.Y.Z` PR (`docs/releasing.md`); don't bump the version, edit released changelog sections or tag by hand outside the cases that doc lists.

The toolchain is pinned in `rust-toolchain.toml` (Rust 1.100.0). GPUI tracks the latest stable Rust, so bump the toolchain together with gpui.

## Crate boundaries (enforced in review)

- **`windlass-core`** is the Windlass kernel (ARCHITECTURE.md §15, `docs/plans/windlass.md`): action registry, approval broker, audit (including the JSONL `file_audit::FileAudit` with rotation, a product filter and per-action redaction), jobs, event bus, secret stores (memory, chain, and `EnvSecretStore<P>` reading `P::SECRET_ENV_PREFIX`), `toml_merge`, entitlements, the approval rule engine (`policy`: a product's `Rule` type plugs in its `Condition`s), per-action `TargetResolver`s and `InvocationId`s, the `approval.*` actions (`register_approval_actions`; the registry denies them to every non-user caller whatever the policy says) and `known_roots::KnownRoots` (the user's approved `(root, id)` pairs; `add` refuses agents, `check_caller` is the policy helper). Handlers read a connection's `ActionContext::client_root`. `KnownRoots` writes (both `file` and `cached_file`) hold an OS lock on `<file>.lock` and keep other processes' entries. A `FileAudit` flushes when dropped. `cli_product_texts!` derives a CLI app's `Product` texts from its program name.
  - It depends on no workspace crate, has no UI, HTTP client or tokio runtime (only `tokio::sync`), and names no product: no HTTP, requests, hosts, URLs, browser, Dispatcher or Quarry in its API or docs.
  - Product values come in through its `Product` trait (event type, approval texts, caller labels, input redaction); Dispatcher's is `dispatcher_core::action::Dispatcher`.
  - `dispatcher-core` re-exports it at the old paths (`Registry`, `ApprovalBroker`, `EventBus` are aliases for Dispatcher). Dispatcher-only methods are extension traits: `ActionContextExt` (`events`, `policy_target`), `ApprovalPolicyExt`, `SecretKeyExt`, `CallerSecretEnvExt`, `TargetCheckExt`.
  - The JSON of every event is pinned by `crates/dispatcher-core/tests/event_json.rs`; the `approval.*` schemas keep Dispatcher's descriptions through `actions/approval_schema.rs`.
  - `RegistryBuilder::shared_policy`/`shared_audit` take an `Arc<dyn …>`, so a product shares one sink or policy without a newtype.
- **`windlass-keychain`** is the OS keychain as a `SecretStore` (keyring-core 1.x and the per-OS stores; ARCHITECTURE.md §5, Secrets). It depends only on `windlass-core`; entries are `<keychain_service>:<workspace_id>` / `<scope>/<name>`, the service prefix passed in by the product (`AppIdentity::keychain_service`). Tests use `keyring_core::mock::Store`, never the real keychain. Dispatcher's wiring (`dispatcher_host::keychain`) and `crates/dispatcher-host/tests/keychain.rs` pin its item and variable names.
- **`windlass-cli`** is the CLI machinery every product shares, as plain functions, configured by a `CliApp` (identity, binary name, message texts, `error_prefix`): coding-agent detection (`AgentDetector`: the harnesses' variables plus `<PREFIX>_CALLER`), exit codes (`Code`, `Exit`, `code_of`, `code_for`), `is_unanswerable` and the user-only refusal (`refuse_for_agent`, `user_only`), daemon wiring (`spawn`: spawn/connect/`check_build`; `backend`: `open_backend::<P>`, `ForwardSecretEnv`, `outcome_message`; `agent_backend::AgentCliBackend`), `daemon` (start/stop/restart/status), `approvals` and `console` (list/watch/allow/deny/grants/revoke and the prompt), `harness`, `edit` and `mcp_config` (snippets and `--apply`), `output` (JSON, tables), `run_main` (error printing, exit codes, exit 3 after an unanswerable approval, flushing the process's `audit` log) and `daemon::run_foreground` (a standard `daemon run` over a `windlass_daemon::RegistryApp`). `open_backend_at` sends the command's workspace as the connection's client root (`CliApp::client_info_at`); `AgentCliBackend` treats an in-process `approval_required` as unanswerable (keeps the code, adds the advice, exit 3). Opt-in features: `mcp` (`windlass_cli::mcp`: the stdio proxy to the daemon; MCP over HTTP in `run_foreground`) and `clap` (`windlass_cli::commands`: the standard subcommands as clap types and handlers, `daemon`, `approvals`, `mcp`, `mcp config`, `actions list`, `call`, `setup`, `completions`, behind an app's `AppRuntime`; `commands::parse` fills in the program name, tool groups and MCP HTTP address). It depends on `windlass-core`, `windlass-protocol` and `windlass-daemon` (and `windlass-mcp` with `mcp`). `dispatcher-cli`'s `agent_caller`, `exit`, `daemon_spawn` (Dispatcher's `CliApp`: `daemon_spawn::app()`), `backend`, `commands::{daemon,approvals,console,harness,edit,mcp_config}` are thin over it and keep `DISPATCHER_CALLER`, `DETECTION_VARS` and every message.
- **`dispatcher-core`** is the workspace model, TOML I/O, interpolation, action registry, events, and the `SecretStore`, `Transport` and `Entitlements` traits.
  - The approval rule engine is the kernel's (`windlass_core::policy`: rule files, first match wins, explanations, pluggable `Condition`s); `dispatcher-core/src/policy/` keeps Dispatcher's `PolicyRule` (`host`, `env`, `method`), its fixed and built-in rules and `RequestTarget` resolution. `tests/policy_snapshot.rs` pins what the policy shows byte for byte (`UPDATE_SNAPSHOTS=1` rewrites it; any diff is a user-visible change).
  - Target resolution is a per-action `TargetResolver` the registry runs before `ApprovalPolicy::decide`; wrapping policies forward `decide`, `check_with_target` and `resolvers`.
  - No UI dependencies, no HTTP client, no tokio runtime (only `tokio::sync`).
  - It depends only on `windlass-core` (whose modules it re-exports).
- **`dispatcher-http`** holds the transports and installs them into core's `Transports` service: direct (reqwest) and impersonated (wreq, feature `impersonate`) share one engine (`engine.rs`) and one test suite (`tests/suite`). It depends only on core. `request.send` itself is a core action (ARCHITECTURE.md §4).
- **`dispatcher-host`** is the composition root: it builds the registry with every first-party module and owns the tokio runtime.
  - The CLI and the app create a `Host`. Neither assembles modules itself.
  - Its `keychain` (the kernel's keychain store with `DISPATCHER`'s service) and `audit` (`FileAudit`: the kernel's with Dispatcher's filter, masking, 20 MiB and one rotated file; `<state dir>/dispatcher/audit.jsonl` from `AppIdentity::audit_path`) are thin; the audit lines are pinned by `audit::tests::lines_are_pinned`.
- **`windlass-protocol`** is the daemon wire protocol, `Backend` trait (its `Event` is the product's event type, any `WireEvent`), server loop and client. It depends only on `windlass-core`, and like every `windlass-*` crate it names no product (no HTTP, requests, browser, Dispatcher, dispatch or Quarry in its API or docs; existing wire names a test pins are fine). `ClientInfo::root` (optional) is the connection's client root, attached to every invocation on it; in-process, `RegistryBackend::with_client_root` does the same. `RegistryBackend::try_tokio` fails with `NoRuntime` outside a runtime (`tokio` never panics: it spawns on the runtime current at each job). `MapInvocation` wraps a backend and changes only its invocations. Every protocol error but an action's carries `details.daemon` (`is_connection_error`). `AppIdentity::config_file`/`state_file` (with `<PREFIX>_*` overrides), `policy_path` (`<PREFIX>_POLICY_FILE`) and `audit_log_path` (`<PREFIX>_AUDIT_LOG`) spare apps the `dirs` crate.
  - Product names and paths come from an `AppIdentity` (ARCHITECTURE.md §2b, "Product identity"): socket dir, `<PREFIX>_*` env vars, server name, version, release flag. `dispatcher-protocol` holds Dispatcher's (`DISPATCHER`, in `dispatcher_identity.rs`, plus shims for the pre-identity API: `default_socket_path()`, `SOCKET_PATH_ENV`, `serve`) and re-exports the rest, with `Backend` (a trait alias: implement `windlass_protocol::Backend` with `type Event = Event`), `Client`, `EventStream`, `RegistryBackend` and `Checked` fixed to Dispatcher's `Event`. Use `ServerConfig::new(&DISPATCHER)` and `BuildInfo::current_for(&DISPATCHER)`. `crates/dispatcher-daemon/tests/identity.rs` pins Dispatcher's paths and variable names.
  - It also owns the build identity (`build_info`, from its `build.rs`: commit and dirty flag only) and `replace_if_outdated`, which the CLI and the app use to replace an outdated, idle daemon (ARCHITECTURE.md §2b, "Upgrades"). A release build is the identity's `release_build`: `DISPATCHER` reads `DISPATCHER_RELEASE_BUILD` at compile time. Tests fake two builds with `DISPATCHER_TEST_BUILD_ID` / `DISPATCHER_TEST_VERSION` (the identity's `<PREFIX>_TEST_*`), honoured only in debug builds.
- **`dispatcher-agent`** is the built-in agent: providers (Anthropic, OpenAI-compatible), the tool loop and the `agent.*` actions. It depends on core and protocol, never on host. Its tests use wiremock and fixed env lookups; never a real API or keychain.
- **`windlass-daemon`** is the daemon lifecycle (lock, socket lifecycle, job GC, idle exit, executable watch, signals, logging), built on `windlass-protocol` and parameterized by an `AppIdentity` (server name, version, build-id overrides, thread names) and a product's `DaemonApp` (registry, backend, `start`, `spawn_tasks`, `busy`, `pinned`, `stop`). `DaemonConfig::no_responder_timeout` and, in debug builds, `<PREFIX>_TEST_NO_RESPONDER_MS` set the broker's no-responder timeout. `RegistryApp` is a ready `DaemonApp` over a registry; with the `mcp-http` feature, `with_mcp_http` also serves MCP over HTTP (bound before the socket, pins the daemon).
  - **`dispatcher-daemon`** is Dispatcher's daemon on it, built on host, protocol and mcp: its `DaemonConfig` (`DaemonConfig::new` uses `DISPATCHER`), the `.dispatcher/` file watcher, the browser bridge, the MCP clients' shutdown, the optional MCP HTTP endpoint and `daemon_host_builder`. `dispatch daemon run` is its entry point.
- **`windlass-mcp`** is the MCP server (rmcp 3.x): `McpServer<E>` turns any `Backend`'s specs into tools (tool name = action id): the product's default groups, more with `--tools`/`?tools=`, never ones MCP callers can't use (`approval.*`, `secret.*`, plus the product's hidden actions; Dispatcher adds `agent.*`, `*.allow`); compact schemas, no `outputSchema`, results as compact JSON text once and calls into it as `Caller::Mcp { client }`. It depends on `windlass-core` and `windlass-protocol` only and reads kernel events from the backend's event type with `kernel_event`. `ToolCatalog::hidden_arguments` takes tool patterns (`("*", "workspace")`); `http_token` holds the HTTP endpoint's token file helpers and `bind`. Over HTTP, `?root=` (percent-encoded, absolute) on the endpoint URL is each call's client root; `PerClientBackend` drops a connection on `is_connection_error`, not on a message prefix.
  - Product values come from an `McpProduct`: its `AppIdentity` (server/client info, `mcp.toml` location `$<PREFIX>_MCP_CONFIG` / `<config dir>/<config_dir>/mcp.toml`, secret naming), instructions, `ToolCatalog` and approval hint. It also holds the streamable HTTP router (token + origin guard); a daemon serves its HTTP endpoint, a CLI its stdio transport.
  - **`dispatcher-mcp`** holds Dispatcher's preset (`dispatcher_mcp::dispatcher`: `product()`, `ToolGroup`/`ToolGroups`, `default_config_path()`, `HTTP_ADDR`), aliases fixing the server types to Dispatcher's `Event` (`McpServer`, `SharedBackend`, `PerClientBackend`, `Connect`, `DynBackend`), and Dispatcher's MCP tests. `tests/snapshot.rs` pins the tool list per group, the full `tools/list` (`tests/snapshots/tools-all.json`; `UPDATE_SNAPSHOTS=1` after an intended action description/schema change), server info and the config path. stdout of `dispatch mcp` is the MCP channel: log to stderr only.
  - It is also the MCP **client** (`windlass_mcp::client`, generic over the registry's product): servers from `<config dir>/dispatcher/mcp.toml` (`$DISPATCHER_MCP_CONFIG`) connect in the background and their tools become runtime actions `mcp.<server>.<tool>` (`Registry::register_runtime`/`replace_runtime`, which emit `ActionsChanged`). The host installs it only with `HostBuilder::mcp_clients(true)`; the daemon does, embedded hosts don't. Our MCP server hides `mcp.<server>.<tool>` unless `expose_mcp_client_tools(true)`.
  - `dispatch mcp` proxies connect with `reconnects: true`: an idle proxy doesn't keep an outdated daemon alive, and `McpServer` retries once, on a new connection, a call that never ran (`windlass_protocol::is_retryable`).
  - Client tests (`windlass-mcp/tests/client.rs`, on a bare kernel registry) use the `test-server` feature (a small rmcp server and the `windlass-mcp-test-server` binary), turned on for tests by the crate's dev-dependency on itself. Tests must not leave child processes behind (`pgrep -fl windlass-mcp-test-server`).
- **`dispatcher-browser`** is the browser bridge (ARCHITECTURE.md §8c): the `BrowserBridge` service (a private Unix socket next to the daemon's, served only by the daemon), the native-messaging relay (`dispatch browser native-host`), host-manifest install, the `browser.*` actions, `BrowserPolicy`, the in-page transport and `SyncedSession` (core's `BrowserSession`: per-domain consent and synced cookies for `request.send`). It also does agent browsing over CDP (`cdp/`: a Dispatcher-launched Chrome on `--remote-debugging-pipe`, never a debugging port; §8d). It depends on core only, never on host or protocol (the CLI finds the daemon socket).
  - Cookies live only in the `SecretStore` (`dispatcher:browser` / `cookies/<domain>`); never in config, outputs, events, logs or `Debug`. Captured sensitive headers are masked on arrival.
  - Tests use a fake extension peer on a temp socket and in-memory pipes for native-messaging framing; never a real browser or keychain.
  - The CDP client is hand-rolled over `serde_json::Value`; add methods as needed, don't pull in a generated-bindings crate.
  - Tests never start a browser: `CdpSessions::set_launcher` takes a fake (`tests/cdp.rs` has one speaking CDP over an in-memory pipe). The real-Chrome test is `#[ignore]` and gated on `DISPATCHER_TEST_CHROME=1`; tests must leave no Chrome behind (`pgrep -fl "Chrome.*dispatcher"`).
  - Agents never type credentials (`browser.type` refuses password/OTP/card fields for every caller), `browser.eval` is asked every time (`AskScoped { scope: None }`), and agent navigation is approved per host.
- **`extension/`** is the Chrome MV3 extension (TypeScript, pnpm). `pnpm typecheck` (`tsc --noEmit`) and `pnpm test` must pass before commits that touch it; `pnpm build` writes `extension/dist/` (dev build, keeps the manifest `key`), `pnpm build:store` writes `extension/dist-store/` and the Chrome Web Store zip (no `key`). Store listing material: `extension/store/`.
- **`windlass-ui`** is the Windlass app shell (ARCHITECTURE.md §7, §15): the `gpui-component` wrapper (`src/ui/`), the command palette (`Palette<C>`), the approval cards (`ApprovalStack`) and status-bar pieces. It depends on `windlass-core`, gpui and gpui-component only, never on a `dispatcher-*` crate, and names no product (no HTTP, requests, browser, Dispatcher, Quarry). Products plug in through `ActionClient` (invoking actions; the app's `Api` implements it) and `ApprovalPresenter` (caller labels, confirmation cards, error wording). Anything only Dispatcher draws stays in `dispatcher-app`.
- **`dispatcher-cli`** and **`dispatcher-app`** are thin clients.
  - They invoke actions through the host and must not reimplement behavior.
  - The app may import core model types for rendering.
  - The CLI is clap derive with one module per subcommand under `src/commands/`. Parse with `cli::parse`/`cli::command` (they add the grouped top-level help); a new command also goes in a `cli::GROUPS` heading and gets `after_help` examples. The global daemon flags are hidden per command and listed once at the top. One-off requests (`get`, ..., `send`) are `request.send` with an inline `request`. Commands that invoke actions get their `Arc<dyn Backend>` from `commands::open` / `backend::open_backend`: by default a running daemon if one answers, else an embedded `Host` (never auto-started; `--daemon` starts it via `daemon_spawn::connect_or_start`, `--no-daemon` forces embedded, `$CI` means embedded). Exceptions: `agent` defaults to the daemon and starts it (approvals need a responder; `--no-daemon` answers them in-process via `open_backend_with`), and `approvals` only connects. Exit codes: 0 ok, 1 failed, 2 usage/workspace (including `invalid_input`/`not_found` action errors and agent `no_credentials`), 3 daemon not running, 130 Ctrl-C.
  - CLI tests run with `--no-daemon` and `DISPATCHER_SECRETS=env` (no keychain access; `memory` for `secret.set`), against wiremock. Tests that go through a daemon or the agent also set `HOME` to a temp dir (agent.toml, sessions, audit log), an empty `PATH` (no real `ant`) and `--socket` to a temp path; `daemon run` honours `DISPATCHER_SECRETS` too. Harness tests (`mcp config --apply`, `skill`, `setup`) clear the env (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, `REX_SESSION` included), set `HOME` to a temp dir and put fake `claude`/`codex`/`grok`/`rex` scripts on `PATH`: never the real configs.
  - A coding agent running `dispatch` (detected from `CLAUDECODE`, `CODEX_SANDBOX`, `CURSOR_AGENT`, `AI_AGENT`, `DISPATCHER_CALLER=agent[:name]`, ...; `agent_caller`) runs as `Caller::AgentCli { harness }` through the approval rules, exits 3 when an approval can't be answered, and is refused user-only commands (`lib.rs::user_only`). CLI tests must `env_remove` every `agent_caller::DETECTION_VARS` entry (they may run inside a harness).
  - Secrets are written only through `secret.set`/`secret.delete`; agents and MCP are denied `secret.*` in the policy, and its whole input is masked in approvals and audit (`redact_action_input`).
- **`quarry-core`**, **`quarry-daemon`** and **`quarry-cli`** are the Quarry spike (docs/plans/windlass.md): a database client built only on `windlass-*` crates (its own `Product`, `quarry_core::Quarry`; its own `AppIdentity`, `quarry_daemon::QUARRY`, with socket `quarry.sock`). `quarry-daemon` holds the identity, the daemon's registry options and the MCP presets; `quarry-cli` adds its domain commands to the kernel's standard ones (`windlass_cli::commands`, Quarry's `AppRuntime` in `backend.rs`). They never depend on a `dispatcher-*` crate, have their own `version = "0.0.1"`, `publish = false` and `release = false` in release-plz.toml. Kernel friction goes in `docs/plans/quarry-friction.md`. Tests use `QUARRY_SECRETS=memory`, `QUARRY_AUDIT_LOG` in a temp dir and remove every agent-detection variable; daemon tests also use `--socket` in a temp dir, a temp `HOME` and an empty `PATH`, and stop their daemons; Postgres tests skip unless `QUARRY_TEST_POSTGRES_URL` is set.
- **All mutation goes through actions.** If the UI needs to change something and no action does it, add the action (with schemas) first. This keeps the agent, MCP and CLI at parity with the UI.
- **`gpui-component` stays inside `windlass-ui/src/ui/` and `dispatcher-app/src/ui/`.** It churns weekly, so keep the blast radius small. The app's `ui` re-exports `windlass_ui::ui` and adds only app-only widgets.

## Conventions

- **Action ids** are `noun.verb`, dotted, lowercase: `request.send`, `workspace.open`.
  - Inputs and outputs are serde structs deriving `schemars::JsonSchema`.
  - Every action declares a `SideEffect`: `Read`, `Write` or `External`.
  - `mcp.<server>.<tool>` ids are generated (names sanitized to `[a-z][a-z0-9_]*`); don't hand-write actions under `mcp.<x>.<y>`.
  - `Registry::specs()`/`spec()` return owned specs: runtime actions can change at any time.
- **Errors.**
  - Libraries use `thiserror` enums.
  - At the action boundary, errors become `ActionError { code, message, details }`.
  - Binaries may use `anyhow`.
  - No `unwrap()` or `expect()` outside tests, except for invariants with a comment explaining why.
- **Secrets** never appear in workspace files, logs, `Debug` output, or action outputs; wrap them in `Secret`. Tests use the mock or in-memory secret store, never the real keychain.
- **Workspace writes** go through `toml_edit`, preserving the user's comments and key order. Round-trip tests protect this.
- **Async.** GPUI has its own executor. To reach tokio, call `Host` methods from `cx.spawn`, which return runtime-agnostic futures. Never block the GPUI foreground thread.
- **Dependency pins.**
  - `gpui`, `gpui_platform` and `gpui-component` are pinned exactly.
  - Before bumping them, read GPUI's `RELEASE_NOTES.md` and gpui-component's changelog.
  - `jsonschema` is used with `default-features = false`.
- **Open-core readiness** (ARCHITECTURE.md §10).
  - Never gate a local feature behind payment.
  - Paid features would be separate modules behind the `Entitlements` trait, in a separate repo. Don't add license checks to core code.

## Layout

```
crates/windlass-{core,keychain,cli,protocol,daemon,mcp}/  the Windlass kernel
crates/windlass-ui/         the Windlass app shell (GPUI)
crates/dispatcher-{core,http,host,protocol,daemon,mcp,agent,browser,cli,app}/
extension/                 Chrome MV3 extension (TypeScript)
tests/fixtures/            shared fixture workspaces
scripts/, packaging/       macOS bundle, CLI tarballs, Homebrew cask and formula templates
site/                      dispatche.rs (Astro + Starlight); reference pages generated from site/generated/
scripts/docs-export.sh     dispatch docs export into site/generated/
ARCHITECTURE.md            decisions and reasons
```

## Local setup notes

- On macOS, gpui uses the `runtime_shaders` feature, so the Xcode Metal Toolchain isn't required to build.
- On Linux, CI installs these packages: `libfontconfig-dev libwayland-dev libxkbcommon-dev libxcb1-dev libxkbcommon-x11-dev libvulkan1` (the `impersonate` job adds `cmake clang libclang-dev` for BoringSSL).
- Parked features (ARCHITECTURE.md §14) stay hidden and off by default; don't put them back on the main path (help groups, README, MCP groups, the app's default UI) without a decision there. The impersonated transport (`dispatcher-http` feature `impersonate`, wreq + BoringSSL) is a non-default feature, not in release builds; it needs cmake. Never use wreq-util 0.1 or the (L)GPL 2.x/3.0 RCs. Agent browsing: `agent_browsing` in browser.toml. Built-in agent in the app: Settings → Advanced.
- The Chrome extension (`extension/`) uses pnpm and Node ≥ 23.6 (tests run the `.ts` files directly): `pnpm install`, then `pnpm typecheck`, `pnpm test`, `pnpm build`. Typecheck and tests must pass before commits.
