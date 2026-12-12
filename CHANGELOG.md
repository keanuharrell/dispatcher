# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project will adhere to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
once it has releases.

## [Unreleased] — M4

Milestone 4: impersonated sends, sending with your browser session, and
agent browsing over CDP.

### Added

- **One-off requests from the CLI.** `dispatch get|post|put|patch|delete|head
  URL` and `dispatch send METHOD URL` send a request with no workspace:
  curl-style `-d/-H/-q`, httpie-style items (`Header:value`, `name==value`,
  `field=value`, `field:=json`), `http://` by default for localhost and
  `:PORT`. The body goes to stdout (JSON pretty-printed), a `200 OK · 34 ms ·
  1.2 KB` summary to stderr; `--json` prints one object; exit 1 on status ≥
  400. `--save ID` stores the request in the workspace.
- **`request.send` takes an inline `request`** (the request-file shape) as an
  alternative to a saved `id`; without `workspace` it is sent outside any
  workspace. Agents' and MCP clients' sends still ask for approval.
- **CLI discoverability.** Bare `dispatch` prints a status screen (workspace,
  daemon, browser extension, agent credential) with suggested next commands;
  `dispatch ls` lists saved request ids; `dispatch help agents` prints a
  compact guide for coding agents (also in the README); `dispatch
  completions <shell>`, `dispatch open` and `dispatch setup`.

- **Impersonated send mode.** `mode = "impersonated"` sends a request with a
  real browser's TLS handshake, HTTP/2 settings and default headers, on
  `wreq` 0.16 and `wreq-util` 0.2 (Apache-2.0). `profile` picks the browser:
  `chrome` (the default), `edge`, `firefox`, `opera`, `safari`, `okhttp` (each
  its newest version) or a versioned profile such as `chrome_149`. It follows
  exactly the direct mode's redirect, credential-stripping, timeout, body-cap
  and error rules: both transports now share one engine and one test suite.
  It needs per-domain enablement by you (`dispatch browser impersonate allow
  <domain>`, `browser.impersonate.allow|revoke`; denied to agents and MCP
  clients). Behind the `impersonate` cargo feature of `dispatcher-http`,
  which the `dispatch` CLI and the app enable by default. For your own apps
  and authorized testing.
- **`transport.list`** lists the send modes this build has and, for
  impersonated, the default profile, the aliases and every profile.
- **Browser cookies for direct and impersonated sends.** `cookies =
  "browser"` on a request (or `overrides.cookies`) adds the cookies the
  extension synced for the URL's domain, only for domains whose cookie sync
  you allowed, filtered by domain, path, `Secure` and expiry. They are read
  from the keychain at send time, masked like secrets everywhere, never
  written to workspace files or response records, audited as
  `browser.cookies.use`, and agents and MCP clients are always asked first
  unless the domain has `agents = "allow"`. Core gained the
  `BrowserSession` service for this (implemented by `dispatcher-browser`).
- **CLI:** `dispatch run --mode direct|impersonated|in-page`, `--profile
  NAME` (implies impersonated) and `--browser-cookies`; `dispatch browser
  impersonate allow|revoke <domain>`.
- **App:** the request editor has a send-mode select, a browser-profile
  select for impersonated requests and a "Browser cookies" switch.
- **Agent browsing over CDP.** Dispatcher launches its own Chrome (a
  separate profile under the data directory, `--remote-debugging-pipe`, no
  debugging port) and drives it with a small built-in CDP client. New
  actions: `browser.session.start|stop|list`, `browser.navigate`,
  `browser.snapshot` (an accessibility outline with element refs, sized for
  LLM context), `browser.click`, `browser.type`, `browser.screenshot`,
  `browser.wait_for` and `browser.eval`. New CLI: `dispatch browser
  session start|stop|list`, `navigate`, `snapshot`, `click`, `type`,
  `screenshot`, `wait`, `eval`. Agents are approved per host, `browser.eval`
  is asked every time, and typing into password, one-time-code or card
  fields is refused for everyone.
- **Full-fidelity capture.** Browser sessions feed `browser.capture.*` with
  every request header and the response bodies (masked on arrival like
  extension captures); captures record their `source`.
- **In-page requests without an open tab.** When no extension tab is on the
  origin, a browser session opens a background tab for it.
- **Page-computed auth headers.** `browser.page_auth.allow|revoke` (`dispatch
  browser page-auth`), user-only: in-page requests over a browser session
  may reuse the `Authorization` header the page's own scripts computed for
  the same origin (Google's `SAPISIDHASH`), in memory only.
- **Scoped approvals.** Policies can answer `AskScoped`: "allow for the
  session" then covers one key (a host), or is not offered at all.

### Changed

- **`dispatch --help` is grouped** (Requests, Browser, Agents & MCP, Start
  here, Advanced) and ends with examples; the daemon flags are listed once
  under "Global options" instead of on every command, and every command has
  examples.
- Building the CLI and app now needs cmake (BoringSSL); on Linux also
  `clang libclang-dev`. `--no-default-features` builds without the
  impersonated mode. CI installs them and also checks `dispatcher-http`
  without the feature.
- Request files may have `profile` and `cookies` keys; older builds keep them
  as unknown keys.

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
