# Dispatcher

**Let your coding agent call your real APIs, without handing it your credentials.**

Dispatcher is a local-first HTTP client, CLI and MCP server, written in Rust with
[GPUI](https://gpui.rs). Claude Code, Codex, Cursor or any MCP client can send
requests through it, while you keep control:

- **Approvals per host, environment and method.** Local and dev traffic runs at
  once; a `DELETE` on production waits for your yes in the app or in
  `dispatch approvals watch`.
- **Secrets stay in your OS keychain.** The agent writes `{{token}}`; Dispatcher
  fills it in at send time and masks it (`••••`) in every response, even when
  the server echoes it back. Agents can't store secrets or answer approvals.
- **Your browser session, without the cookies.** The Chrome extension syncs a
  site's session into the keychain, so your agent can call an internal tool
  behind SSO as you, and never sees the session.

![Your agent sends on dev at once, waits for your approval on prod, and is refused when it tries to store a secret](docs/demo-approvals.gif)

It is also a plain HTTP client for you: workspaces are TOML files you commit
next to your code, `dispatch get :3000/users` works like curl, and a native
desktop app edits the same files. Everything you can do, an agent can do too:
every capability is a typed action that the app, the CLI and MCP all call the
same way, under the same rules. The [security model](https://dispatche.rs/guides/security/)
says what is protected and where the limits are.

> **Status:** 0.1.x, as a signed macOS app and a CLI for macOS and Linux. It
> covers workspaces, HTTP, the `dispatch` CLI and daemon, the desktop app,
> MCP, approvals, cURL/HAR/.http import and the Chrome extension bridge. It's
> early: expect changes before 1.0.

![The Dispatcher desktop app showing the Acme API workspace](docs/screenshot.png)

## Install

**The CLI** (macOS and Linux, x86_64 and arm64), into `~/.local/bin`:

```sh
curl -fsSL https://dispatche.rs/install | sh
```

The script verifies the download's SHA-256 and never uses sudo; pass
`sh -s -- --version X --dir DIR` to pin a release or install elsewhere. Every
option is on [dispatche.rs/install](https://dispatche.rs/install).

**With Homebrew**: the app on macOS, or the CLI on macOS and Linux. Homebrew 7
asks you to trust a third-party tap once:

```sh
brew trust keanuharrell/tap
brew install --cask keanuharrell/tap/dispatcher   # macOS: Dispatcher.app, with `dispatch` on your PATH
brew install keanuharrell/tap/dispatch            # or the CLI only (macOS and Linux)
```

**Without Homebrew:** download `Dispatcher-<version>-universal.dmg` (signed and
notarized; macOS 10.15.7 or later) or a `dispatch-<version>-<target>.tar.gz`
from [GitHub Releases](https://github.com/keanuharrell/dispatcher/releases)
and check it against `SHA256SUMS`. The app runs the `dispatch` inside its
bundle; to use it from a terminal, link
`/Applications/Dispatcher.app/Contents/MacOS/dispatch` onto your PATH.

The cask and the formula both provide `dispatch`, so install one or the
other. Releasing is described in [docs/releasing.md](docs/releasing.md).

### Build from source

For contributors, and for platforms without a release (musl, Windows). You
need [rustup](https://rustup.rs); the toolchain is pinned in
`rust-toolchain.toml` (Rust 1.100.0) and installed automatically.
On Linux, also install the GPUI system packages:

```sh
sudo apt-get install -y build-essential pkg-config libfontconfig-dev \
  libwayland-dev libxkbcommon-dev libxcb1-dev libxkbcommon-x11-dev libvulkan1
```

```sh
git clone https://github.com/keanuharrell/dispatcher && cd dispatcher
cargo install --locked --path crates/dispatcher-cli   # installs the `dispatch` binary
cargo run -p dispatcher-app                           # runs the desktop app
```

## Quickstart

**Send a request.** No workspace or setup needed. The [demo API](https://dispatche.rs/demo-api/)
at `dispatche.rs/demo/api` is public, so this works for everyone:

```sh
dispatch get dispatche.rs/demo/api/users                 # https:// is implied for public hosts
dispatch get dispatche.rs/demo/api/users page==2 per_page==5   # query parameters
dispatch post dispatche.rs/demo/api/echo name=ada age:=36      # JSON body from fields (or -d '{"name":"ada"}')
dispatch get :3000/users -H 'Authorization: Bearer x' --json   # your own API on localhost; one JSON object out
```

The body goes to stdout (JSON pretty-printed) and a summary such as
`200 OK · 4 ms · 26 B · application/json` to stderr. Exit codes: `0` below
`--fail-on-status` (default 400), `1` an error status or a connection error,
`2` a usage error. `dispatch` alone prints where you are and what to try next;
`dispatch --help` lists every command.

**Try a ready-made workspace.** `dispatch init --example` creates one for the
demo API (environments, variables, a login token, users, todos, auth, cookies,
slow responses, redirects):

```sh
dispatch init --example && cd dispatcher-demo
dispatch ls
dispatch run .                        # every request; all green
```

**Create your own workspace and save requests:**

```sh
dispatch init my-api && cd my-api     # dispatcher.toml, environments/dev.toml, requests/
cat >> environments/dev.toml <<'EOF'

[vars]
base_url = "https://dispatche.rs/demo/api"
EOF
mkdir -p requests/users
cat > requests/users/list-users.toml <<'EOF'
name = "List users"
method = "GET"
url = "{{base_url}}/users"
EOF
```

Or save a request while sending it: `dispatch get :3000/users --save users/list-users`.
`dispatch ls` lists the saved requests.

**Run it:**

```sh
dispatch run users/list-users                                  # one request, by id (default env: dev)
dispatch run users --var base_url=http://localhost:8080        # a folder, in path order, overriding a variable
dispatch run . --env dev --output json --fail-on-status 500    # everything; JSON for CI
dispatch run users --watch                                     # re-run on every change (uses the daemon)
```

```
✓ 200 GET users/list-users   445 ms     322 B

1 request: 1 passed  in 448 ms
```

Exit codes: `0` all passed, `1` a status ≥ `--fail-on-status` (default 400) or
a network error, `2` a usage or workspace problem such as a missing variable.

**Open the app** on the workspace:

```sh
dispatch open path/to/my-api    # from a checkout: cargo run -p dispatcher-app -- path/to/my-api
```

The app has a request tree, an editor (method, URL, query, headers, body) that
saves as you type, a response viewer (pretty JSON, raw, headers) and a command
palette (⌘K) listing every action. ⌘↵ sends.

## Workspace format at a glance

A workspace is a folder you commit. Request ids are paths under `requests/`
without the extension (`users/create-user`).

```
my-api/
  dispatcher.toml          # manifest: name, id, default_environment, [vars]
  environments/dev.toml    # variables and secret *names*
  requests/users/create-user.toml
  .dispatcher/             # local and gitignored
```

```toml
# requests/users/create-user.toml
name = "Create user"
method = "POST"
url = "{{base_url}}/users"

[[headers]]
name = "Authorization"
value = "Bearer {{token}}"

[body]
type = "json"              # none | json | text | form
content = '''
{ "name": "Ada" }
'''
```

```toml
# environments/dev.toml
name = "Development"

[vars]
base_url = "http://localhost:8080"

[secrets]
# Names only. Values live in the OS keychain, or DISPATCHER_SECRET_TOKEN in CI.
token = { description = "API token for dev" }
```

Store a secret's value once, from inside the workspace; it is prompted (never
an argument, so never in shell history or an agent's transcript), saved in the
OS keychain and declared by name in the environment file:

```sh
dispatch secret set token              # or: pbpaste | dispatch secret set token
dispatch get :8080/me -H 'Authorization: Bearer {{token}}'
dispatch secret list                   # names and where each value comes from
```

`--save` keeps the credentials it recognizes out of the files it writes:
`Authorization`, `Cookie` and API-key headers and parameters, a URL's
`user:password@`, and password/token/secret-like keys in JSON and form bodies
become `{{token}}`-style variables (reusing a stored secret with the same
value, or offering to store it), and a URL starting with the environment's
`base_url` becomes `{{base_url}}/...`. Anything else is written as typed.

Variables resolve from `--var`, then `.dispatcher/local.toml`, then secrets,
then the environment, then the manifest. An unresolved variable fails the send
and names every missing variable; Dispatcher never sends `{{token}}` literally.
Saves keep your comments and key order. Full details:
[ARCHITECTURE.md §5](ARCHITECTURE.md#5-workspace-file-format).

## Send modes

A request's `mode` picks how it goes out (`dispatch run --mode` overrides it):

| mode | what it does | needs |
|---|---|---|
| `direct` (default) | a plain HTTP client request from Dispatcher (reqwest, rustls) | nothing |
| `in_page` | `fetch` from inside an open tab of the site, with its session (see [Browser extension](#browser-extension)) | the extension, `dispatch browser in-page allow <domain>` |

```toml
cookies = "browser"     # direct mode, plus the cookies synced from your browser for this domain
```

`cookies = "browser"` (or `dispatch run --browser-cookies`) works with
`direct` mode for domains whose cookie sync you allowed
(`dispatch browser cookies allow <domain>`). The cookies are read from the
keychain at send time and masked like secrets in every output, and agents
must ask first. Same redirect, timeout and error behavior in every mode:
[ARCHITECTURE.md §6](ARCHITECTURE.md#6-http-engine-and-send-modes).

In-page mode is **for your own apps and authorized testing**, which is why
each domain has to be enabled by you, never by an agent. (A third mode,
`impersonated`, is an advanced build option: see
[Advanced and parked features](#advanced-and-parked-features).)

## One daemon, many clients

Dispatcher can run as a per-user background daemon that owns the open
workspaces, the action registry, responses and background jobs. The app and the
CLI are clients of it over a local socket (JSON-RPC, user-only permissions), so
a `dispatch run` in your terminal shows up live in the app window, and the
daemon's file watcher turns hand edits and `git pull`s into the same events.

```sh
dispatch daemon start      # in the background; `status` and `stop` manage it
dispatch daemon run -v     # or in the foreground, with logs
```

The daemon is optional. Without one, the CLI and the app run everything
in-process ("embedded"); the CLI never starts a daemon unless you pass
`--daemon`, and in CI (`$CI` set) it always runs embedded. See
[ARCHITECTURE.md §2b](ARCHITECTURE.md#2b-process-model-one-daemon-many-clients).

## Use at work

Corporate proxies, TLS inspection with a company root CA, client
certificates (mTLS) and VPN-only hosts are supported. Dispatcher follows
`HTTPS_PROXY`/`NO_PROXY` and the macOS proxy settings, and trusts roots
installed in the system keychain; an environment can also set its own
`proxy`, `ca_file` and client certificate in a `[network]` table. When a
request doesn't connect, `dispatch doctor URL` checks the proxy, DNS, TCP,
TLS (with the server's certificate chain) and HTTP one step at a time and
says what to fix. See
[Using Dispatcher at work](https://dispatche.rs/guides/work/).

## Use in CI

In CI there is no keychain, so secrets come from `DISPATCHER_SECRET_<NAME>`
environment variables (the name uppercased). They are read from the shell that
runs `dispatch`, with or without a daemon. A GitHub Actions job that runs a
whole workspace against an environment `environments/ci.toml`:

```yaml
jobs:
  api-checks:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: Swatinem/rust-cache@v2
      - name: Install dispatch
        run: cargo install --locked --git https://github.com/keanuharrell/dispatcher dispatcher-cli
      - name: Run API requests
        run: dispatch run . --env ci
        env:
          DISPATCHER_SECRET_TOKEN: ${{ secrets.API_TOKEN }}
```

Prebuilt binaries (and a setup action) are planned, which will make the install
step fast. Add `--output json` for a machine-readable report.

## Everything is an action

Every capability is an action with an id, JSON schemas for its input and output
and a side-effect level (`read`, `write`, `external`). The app's command
palette, keybindings and the CLI all go through the same registry, and the CLI
can call any of them directly:

```sh
dispatch actions list                    # id, side effect, title (--json for full schemas)
dispatch call request.get --input '{"id":"users/list-users"}'
dispatch call request.create --input '{"folder":"users","name":"Get user","url":"{{base_url}}/users/1"}'
dispatch call request.send --input '{"id":"users/list-users","env":"dev"}'
```

### Import and export cURL, HAR and .http files

```sh
pbpaste | dispatch import curl --folder users     # a browser's "Copy as cURL (bash)"
dispatch import curl -- curl -X POST https://api.example.com/users -d '{"name":"Ada"}'
dispatch import har session.har --host api.example.com --content-type json
dispatch import http api.http --folder api        # JetBrains / VS Code REST Client
dispatch export curl users/create-user            # {{variables}} kept as written
dispatch export curl users/create-user --resolve --env dev   # filled in, secrets shown as ••••
dispatch export http --folder users -o users.http # for your editor's HTTP client
```

Credentials in imports (`Authorization`, `Cookie`, API keys) are never written
to request files: they become `{{variables}}` such as `Bearer {{token}}`, and
the command lists them. Add `--secret-env dev` to store the values in the
keychain as the `dev` environment's secrets. HAR imports skip static assets
and repeated requests by default. Unsupported cURL options are reported as
warnings, and so are the parts of an `.http` file Dispatcher doesn't import
(file variables, scripts and response handlers, `< file` bodies), with their
line numbers.

In M2 the same registry is exposed over MCP, so any MCP-capable agent gets
these actions as tools, with an approval policy and an audit log for every
non-UI caller.

## Using dispatch from a coding agent

Coding agents (Claude Code, Codex, Cursor, ...) can test your API by running
`dispatch` directly: commands follow curl and httpie conventions, never prompt,
print machine-readable output with `--json` and use stable exit codes.

When an agent runs `dispatch`, the same approval rules apply as over MCP.
Dispatcher recognizes the variables harnesses set in their shells
(`CLAUDECODE`, `CODEX_SANDBOX`/`CODEX_THREAD_ID`, `CURSOR_AGENT`, `GEMINI_CLI`,
`AI_AGENT`; for others, start the harness with `DISPATCHER_CALLER=agent:<name>`,
e.g. `DISPATCHER_CALLER=agent:grok grok`). Sends to this machine, private
networks and reads in dev environments run at once; others wait for you in the
app or `dispatch approvals watch` ("Claude Code (via the CLI) wants to send …"),
and fail with exit code 3 if nobody can answer. Commands that are yours alone
(`dispatch secret set`, `approvals allow|deny|watch`, `approvals rules add|rm`,
`skill install`, `mcp config --apply`, `browser … allow`, `daemon stop`,
`open DIR`) refuse to run for an agent and tell it to ask you. In rules, write
`caller = "any-agent"` for anything that must hold for agents: an agent with a
shell can also reach Dispatcher over MCP under a name of its choosing. Detection is best effort (an agent can unset a
variable): the real boundary is your harness's own permission prompts, plus
Dispatcher keeping secret values out of everything it returns.
`dispatch skill install` writes the guide below as a skill for Claude Code,
Codex and Grok Build (`--project` for the repository's copy, `--agents-md` for
an `AGENTS.md` section), or paste it into your `CLAUDE.md` or `AGENTS.md` (it is
what `dispatch help agents` prints):

<!-- agents-guide:start -->
```markdown
# dispatch: HTTP requests for coding agents

Use `dispatch` to call and test HTTP APIs. It needs no setup and never prompts you.

One-off requests (no workspace needed):
  dispatch get localhost:3000/users                     # :3000/users works too
  dispatch get :3000/users page==2 -H 'Authorization: Bearer {{token}}'
  dispatch post :3000/users -d '{"name":"ada"}'          # JSON body; -d @file.json, -d @- (stdin)
  dispatch post :3000/users name=ada age:=36             # JSON fields: = string, := raw JSON
  dispatch put|patch|delete|head URL ...                 # dispatch send METHOD URL for others
  dispatch get :3000/users --json                        # one JSON object: status, headers, body, json, timing
Flags (curl-like): -d BODY, -H 'Name: value', -q name=value, -X METHOD, -i (headers),
-s (no summary), -o FILE, --timeout SECS, --no-follow, --raw, --fail-on-status N, --trace.
localhost, :PORT and private hosts default to http://, others to https://.

Output contract:
  stdout  the response body (JSON pretty-printed), or with --json one object:
          { ok, status, reason, method, url, headers: [{name, value}], body, json?, body_size,
            duration_ms, timing, response_id, exit_code }
  stderr  one summary line: `200 OK · 34 ms · 1.2 KB · application/json`, errors and hints
  exit    0 status < 400 · 1 status >= 400, connection error or denied · 2 usage error (bad
          flag, URL, missing {{variable}}, unknown id) · 3 needs the user (approval or daemon)

Saved requests (a workspace is a folder with dispatcher.toml, TOML files in git):
  dispatch init                                          # create one in the current directory
  dispatch get :3000/users --save users/list             # save a request while sending it
  dispatch ls [FOLDER] [--json]                          # list saved request ids
  dispatch run auth users/list [--env dev] [--var k=v]   # ids, files or folders, in order (`.` = all)
{{variables}} come from --var, earlier [capture]s of the run, the environment (--env) and, for
secrets, the user's keychain. Request files may also hold [expect] checks (failures exit 1;
--report junit=r.xml for CI) and [capture] values (token = "$.token", kept secret).

Secrets: never put a real credential in a command, file, --var or your reply, and never ask
the user to paste one to you. Write {{token}} (inside a workspace) and ask the user to run
`dispatch secret set token` in their own terminal (it prompts; you never see the value).
`dispatch secret list` shows which are set. --save turns credentials it sees into {{variables}}.

Approvals: you run as an agent, under the user's approval rules. Requests to this machine,
private networks and reads in dev environments run at once. Others (production hosts, writes
outside dev) wait for the user: stderr says `waiting for the user's approval ...`; let it
wait. Exit 3 means nobody could answer: ask the user to open the Dispatcher app or run
`dispatch approvals watch`, then retry. A denial is final: don't route around it. Storing
secrets, answering approvals and changing rules are the user's (`dispatch approvals rules`).

Discover: `dispatch` (status), `dispatch <command> --help`, `dispatch actions list`.
MCP: `dispatch mcp config --client claude-code|codex|grok|cursor|vscode` prints the config
(8 core tools; same approval rules). Errors name the fix: read stderr and retry.
```
<!-- agents-guide:end -->

## Use with your coding agent

Dispatcher is an MCP server, so the agent you already use (Claude Code, Codex,
Grok Build, Cursor, VS Code) can use your workspaces as tools. `dispatch setup`
finds the ones installed and connects each (MCP config plus the skill);
`dispatch setup --yes` does it without asking. One harness at a time:

```sh
dispatch mcp config --client claude-code          # print the config (codex, grok, cursor, vscode, generic)
dispatch mcp config --client codex --apply        # merge it into ~/.codex/config.toml (shows a diff, asks)
dispatch mcp config --client claude-code --apply  # runs `claude mcp add --scope user ...`
dispatch skill install --harness claude-code      # ~/.claude/skills/dispatch/SKILL.md
```

or by hand, in `.mcp.json` at the project root:

```json
{
  "mcpServers": {
    "dispatcher": { "type": "stdio", "command": "dispatch", "args": ["mcp"] }
  }
}
```

The [Use with your agent](https://dispatche.rs/guides/use-with-your-agent/)
page has the exact config for each harness.

Your agent's writes and sends wait for your approval. Answer them in the app,
or keep a terminal approval console open:

```sh
dispatch approvals watch    # prompts for each request: [y]es once / [s]ession / [n]o
dispatch approvals watch --rex   # inside Rex: the same, in a split beside your agent's pane
dispatch approvals          # list what's pending; allow <id> [--session] | deny <id> | grants | revoke <id>
```

Rules in `policy.toml` can allow trusted actions up front
([ARCHITECTURE.md §8b](ARCHITECTURE.md#8b-agents-approvals-and-mcp-m2)).
Agents and MCP clients can never answer approvals or write stored secrets.

## Browser extension

The Chrome extension connects your browser to Dispatcher (Chrome, Chromium,
Brave and Edge on macOS and Linux):

- **Capture** the XHR/fetch requests a page makes and save its endpoints as
  workspace requests in one step (deduplicated, noise left out). Cookies,
  tokens and other credentials are masked before they are stored; saved
  requests use `{{base_url}}`, `{{variables}}` for credentials and your
  synced browser session instead of copied cookies, so your agent can call
  an internal tool behind SSO as you without ever seeing the session.
  Walkthrough: [Call APIs behind your browser login](https://dispatche.rs/guides/browser-sessions/).
- **Cookie sync** for sites you allow: their cookies go into your OS keychain,
  never into workspace files or logs.
- **In-page requests**: `mode = "in_page"` sends a request with `fetch` from
  inside an open tab of the site, with that tab's session.

Install it from the
[Chrome Web Store](https://chromewebstore.google.com/detail/cjggagjjhddnbcmflnhbbcfefbmchclf)
(the listing goes live once the store's review passes), or build it and load
it unpacked:

```sh
cd extension && pnpm install && pnpm build   # then chrome://extensions → Developer mode → Load unpacked → extension/dist
dispatch browser install                     # register the native-messaging host
dispatch daemon start                        # the extension talks to the daemon
dispatch browser status

dispatch browser in-page allow app.example.com     # or use the extension's popup
dispatch browser cookies allow example.com
dispatch browser capture start --domain app.example.com   # or "Capture this site" in the popup
dispatch browser capture groups                            # endpoints, ids collapsed into {id}
dispatch browser capture save                              # pick them (or --all, --match "GET /api/*")
```

Only you can allow a site; agents and MCP clients ask for approval before they
capture, sync cookies or send in-page requests, unless you allow them on a site
with `dispatch browser agents allow <domain>`. Everything they do in the browser
is audited. See [ARCHITECTURE.md §8c](ARCHITECTURE.md#8c-browser-bridge-m3).

## Advanced and parked features

Dispatcher is the API tool your coding agent uses, not another agent or a
scraping tool, so three features are parked: off by default and out of the
main path, but kept (see
[ARCHITECTURE.md §14](ARCHITECTURE.md#14-parked-features)).

- **The built-in agent.** `dispatch agent "add a health check request"`
  still works (`dispatch agent login` stores an API key; `dispatch agent
  --help`), but it is hidden from `dispatch --help`. In the app, turn on
  Settings → Advanced → "Show built-in agent" for the agent panel.
- **Agent browsing over CDP** (`browser.session.*`, `browser.navigate`,
  `browser.snapshot`, `browser.eval`, ...): set `agent_browsing = true` in
  `browser.toml` (or `DISPATCHER_AGENT_BROWSING=1`) and restart the daemon.
  For driving a browser, Playwright MCP or Chrome DevTools MCP are the
  better fit. See [ARCHITECTURE.md §8d](ARCHITECTURE.md#8d-agent-browsing-over-cdp-m4).
- **Impersonated TLS fingerprints** (`mode = "impersonated"`, a real
  browser's TLS and HTTP/2 fingerprint): a cargo feature, not in the release
  binaries. Build with `cargo install --locked --path crates/dispatcher-cli
  --features impersonate` (needs cmake, a C/C++ compiler and libclang:
  `brew install cmake`, or `cmake clang libclang-dev` on Linux), then allow
  each domain with `dispatch browser impersonate allow <domain>`. Other
  builds refuse impersonated sends with a clear error.

## Roadmap

| Milestone | Scope |
|-----------|-------|
| **M1** ✅ | Workspace format, action registry, HTTP direct mode, `dispatch` CLI and daemon, desktop app with editor, response viewer and command palette |
| **M2** ✅ | MCP server (expose actions) and client (consume tools); the agent panel (parked since v0.2) |
| **M3** ✅ | cURL/HAR import, Chrome extension: capture, cookie sync, in-page requests |
| **M4** ✅ | Sending with browser cookies; impersonated mode and CDP agent browsing (both parked since v0.2) |
| M5 | Stable WASM component plugin API |

In-page (and impersonated) modes are meant for your own applications and for
authorized testing; each needs you to enable it per domain. See
[CHANGELOG.md](CHANGELOG.md) for what shipped and
[ARCHITECTURE.md](ARCHITECTURE.md) for the design.

## Contributing

Contributions are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md) (dev
setup, crate boundaries, DCO sign-off) and the
[good first issues](https://github.com/keanuharrell/dispatcher/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22).
Report security problems privately, as described in [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this work, as defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.
