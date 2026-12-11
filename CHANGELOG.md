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
