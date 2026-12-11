# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project will adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
once it has releases.

## [Unreleased] — M5: AI module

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
