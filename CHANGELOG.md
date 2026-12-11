# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project will adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
once it has releases.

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

### Fixed

- **Compressed captured bodies.** A request whose body the page sent with
  `Content-Encoding: gzip` (YouTube's `youtubei` API, for one) was saved by
  `browser.capture.save` with the `Content-Encoding` header and no body at
  all. The daemon now decodes `gzip`, `deflate` and `br` bodies on arrival
  (at most 1 MiB decoded), masks the decoded JSON/form fields, and saves
  the plain body without `Content-Encoding`/`Content-Length`. When a body
  can't be kept (too large, a file upload, undecodable or binary), the
  extension and daemon record why and `browser.capture.save` returns (and
  the CLI prints) a warning instead of a silently empty request.
  `X-Goog-Api-Key` is masked like other API key headers, and Chrome's
  `X-Client-Data` is no longer copied into saved requests.
- **Readable `dispatch browser capture list`.** It prints the host and path
  with the query string elided (`?…`) instead of full URLs, and cuts lines
  to the terminal's width when stdout is a terminal. `--json` is unchanged.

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
