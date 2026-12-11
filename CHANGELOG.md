# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project will adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
once it has releases.

## [Unreleased] — M6

Milestone 6: containers.

### Added

- **Containers module** (`dispatcher-containers`, bollard 0.22). Finds the
  Docker-compatible engines on the machine (`DOCKER_HOST`, Docker contexts,
  Docker Desktop, OrbStack, colima, Rancher Desktop, rootless and rootful
  Podman, plus `containers.toml`) and exposes them as actions:
  `container.engines`, `container.list`, `container.inspect`,
  `container.start`, `container.stop`, `container.restart`,
  `container.remove` (needs `confirm: true`), `container.logs` (snapshot, or
  a follow job streaming `container_log` events), `container.stats`,
  `container.exec`, `container.run`, `image.list`, `image.pull` (job with
  layer progress) and `image.remove`. Reads run at once for agents and MCP
  clients; changes, exec, run and pulls need approval. Credential-looking
  environment values are masked in `container.inspect`.
- **`dispatch containers`** `ls|inspect|start|stop|restart|rm|logs [-f]|stats|exec|run|engines`
  and **`dispatch images`** `ls|pull|rm`, with `--engine` and `--json`.
  `logs -f` follows until Ctrl-C or the container stops; `exec` exits with
  the command's exit code.
- **Containers panel** in the app (⌘⇧C): containers with their state,
  start/stop/restart, a logs viewer that follows, and the inspect JSON.

## [Unreleased] — M5

Milestone 5: the AI module.

### Added

- **Prompt files.** `prompts/<id>.toml` holds a model, system prompt,
  messages with `{{variables}}` (the same interpolation as requests, with
  workspace environments and secrets), params (`max_tokens`, `effort`,
  `temperature` for OpenAI-compatible servers, `max_turns`), default vars and
  tools. Actions `prompt.list`, `prompt.get`, `prompt.create`,
  `prompt.update` and `prompt.delete` keep comments and unknown keys and
  check revisions.
- **Recorded runs.** `prompt.run` streams the answer and records every
  request body and response, token usage, latency, time to first token, the
  stop reason and each tool call with its input and output. Tools can answer
  with a canned `response` or run a Dispatcher `action` (approvals apply);
  other calls stop the run so they can be inspected. Secret values are
  masked in records and events. `prompt.runs` and `prompt.result` read the
  in-memory history.
- **Model comparison.** `prompt.compare` runs one prompt on up to 8 models
  at once and returns the runs side by side.
- **Evals.** `evals/<id>.toml` lists cases (vars) and assertions:
  `contains`, `not_contains`, `equals`, `regex`, `json_valid`,
  `json_schema`, `tool_called` and `llm_judge`. `eval.run` runs case ×
  model pairs concurrently and returns per-case results and a pass rate
  checked against a threshold.
- **MCP inspector.** `mcp.inspect` shows a connected server's info,
  capabilities, tools with full schemas, resources and prompts;
  `mcp.call`, `mcp.read_resource` and `mcp.get_prompt` show the raw JSON-RPC
  exchange.
- **Playground (app).** ⌘⇧A shows the prompt playground: pick a prompt,
  edit its system prompt, user message and vars, run it on one model or
  compare several side by side with streamed output, tokens, latency, time
  to first token, stop reason and tool calls.
- **CLI.** `dispatch prompt list|run|compare`, `dispatch eval list|run`
  (exit 1 when an eval fails, for CI) and `dispatch mcp inspect <server>
  [--call TOOL --args JSON]`.

## [Unreleased] — M3

Milestone 3: the browser bridge and cURL/HAR import.

### Added

- **Browser bridge.** A Chrome MV3 extension (`extension/`) and the
  `dispatcher-browser` crate. The extension reaches the daemon through Chrome
  native messaging (`dispatch browser install` registers the host for
  Chrome, Chromium, Brave and Edge on macOS and Linux). It captures XHR/fetch
  requests (credentials masked on arrival; `browser.capture.save` turns one
  into a workspace request), syncs the cookies of domains you allow into the
  OS keychain only, and runs `request.send` with `mode = "in_page"` as a
  `fetch` inside an open tab of the site. Per-domain consent lives in
  `browser.toml` and only you can grant it; agents and MCP clients always need
  approval for browser actions unless a domain allows them, and every
  browser action is audited. New actions: `browser.status`,
  `browser.domains`, `browser.cookies.list|allow|revoke|sync`,
  `browser.in_page.allow|revoke`, `browser.agents.allow|revoke`,
  `browser.capture.start|stop|clear|save` and `browser.captures`. New CLI:
  `dispatch browser status|domains|cookies|in-page|agents|capture|install|uninstall`.
- **cURL and HAR import, cURL export.** `import.curl` parses a cURL
  command (Chrome/Firefox "Copy as cURL", docs snippets: quoting, `$'...'`,
  line continuations, `-X -H -d --data-* --data-urlencode --json -G -I -u -b`
  and more; unsupported options are warnings) and `request.from_curl` saves
  it. `request.to_curl` renders a saved request, keeping `{{variables}}` or
  resolving them with secrets masked. `import.har` turns a HAR file into
  requests, skipping static assets and duplicates, with host, method and
  content-type filters. Credentials in imports (`Authorization`, `Cookie`,
  API keys) become `{{variables}}` instead of landing in workspace files, and
  can be stored as environment secrets. CLI: `dispatch import curl`,
  `dispatch import har` and `dispatch export curl`. App: "Copy as cURL"
  and "Import cURL from Clipboard" in the command palette.

## [Unreleased] — M1

Milestone 1: the headless core, the `dispatch` CLI, the daemon and the desktop
app. Nothing is published yet; build from source.

### Added

- **Workspace format.** A workspace is a folder of TOML files:
  `dispatcher.toml`, `environments/*.toml` and one file per request under
  `requests/`. Request ids are paths (`users/create-user`). Saves go through
  `toml_edit` and keep comments, key order and unknown keys. Broken files
  become diagnostics instead of blocking the workspace. Files carry a
  content-hash revision, and stale writes fail with `conflict`.
- **Interpolation.** `{{name}}` variables with strict resolution (every missing
  name is reported, nothing is sent with a placeholder) and a fixed precedence:
  invocation vars, `.dispatcher/local.toml`, secrets, environment, manifest.
- **Secrets.** Environment files declare secret names only. Values come from
  the OS keychain (macOS Keychain, Secret Service, Windows Credential Manager)
  or `DISPATCHER_SECRET_<NAME>` in CI, and are masked in outputs and errors.
- **Action registry.** Every capability is an action with an id, JSON schemas,
  a side-effect level, an approval policy hook, an audit hook, cancellation and
  background jobs. M1 actions: `workspace.open`, `workspace.list`,
  `request.get`, `request.create`, `request.update`, `request.delete`,
  `request.send` and `response.get`.
- **HTTP direct mode** on reqwest with rustls: HTTP/2, decompression,
  per-request redirect handling with credential stripping across origins,
  timeouts, total/TTFB/download timing and classified transport errors.
- **`dispatch` CLI.** `run` (ids, files or folders; `--env`, `--var`,
  `--parallel`, `--output json`, `--fail-on-status`, CI-friendly exit codes),
  `init`, `actions list`, `call`, `jobs` and `daemon run|start|stop|status`.
- **Daemon.** One per-user process serving any number of clients over JSON-RPC
  on a user-only Unix socket, with a single-instance lock, a file watcher that
  turns outside edits into events, job garbage collection and an idle exit.
  The CLI and app fall back to an embedded host when no daemon runs.
- **Desktop app (GPUI).** Request tree, request editor (method, URL, query,
  headers, body) with debounced autosave and conflict handling, response
  viewer (pretty JSON, raw, headers), environment select, command palette
  over every action, keybindings, and live updates from other clients through
  the daemon.
- Contributor docs: `CONTRIBUTING.md`, `SECURITY.md`, issue forms and a pull
  request template.

### Fixed

- Logs from `dispatch -v` and `dispatch daemon run` are colored only when
  stderr is a terminal and `NO_COLOR` is unset; log files never are.

[Unreleased]: https://github.com/keanuharrell/dispatcher/commits/main
