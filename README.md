# Dispatcher

**An AI-native, local-first developer workbench**, written in Rust with [GPUI](https://gpui.rs).

Dispatcher is an HTTP client today and grows into Postman, an LLM playground and
Docker Desktop in one fast native app. Workspaces are plain TOML files you
commit next to your code, secrets stay in your OS keychain, and **everything
you can do, an AI agent can do too**: every capability is a typed action that
the app, the `dispatch` CLI and (soon) agents over MCP all call the same way.

> **Status:** Milestone 1 is done: workspace format, action registry, direct
> HTTP sending, the `dispatch` CLI, a background daemon and the desktop app.
> It's early and nothing is stable yet. There are no binary releases; build
> from source.

![The Dispatcher desktop app showing the Acme API workspace](docs/screenshot.png)

## Quickstart

**Install from source.** You need [rustup](https://rustup.rs); the toolchain is
pinned in `rust-toolchain.toml` (Rust 1.100.0) and installed automatically. On
Linux, also install the GPUI system packages:

```sh
sudo apt-get install -y build-essential pkg-config libfontconfig-dev \
  libwayland-dev libxkbcommon-dev libxcb1-dev libxkbcommon-x11-dev libvulkan1
```

```sh
git clone https://github.com/keanuharrell/dispatcher && cd dispatcher
cargo install --locked --path crates/dispatcher-cli   # installs the `dispatch` binary
```

**Create a workspace and a request:**

```sh
dispatch init my-api && cd my-api     # dispatcher.toml, environments/dev.toml, requests/
cat >> environments/dev.toml <<'EOF'

[vars]
base_url = "https://httpbin.org/anything"
EOF
mkdir -p requests/users
cat > requests/users/list-users.toml <<'EOF'
name = "List users"
method = "GET"
url = "{{base_url}}/users"
EOF
```

**Run it:**

```sh
dispatch run users/list-users                                  # one request, by id (default env: dev)
dispatch run users --var base_url=http://localhost:8080        # a folder, in path order, overriding a variable
dispatch run . --env dev --output json --fail-on-status 500    # everything; JSON for CI
```

```
✓ 200 GET users/list-users   445 ms     322 B

1 request: 1 passed  in 448 ms
```

Exit codes: `0` all passed, `1` a status ≥ `--fail-on-status` (default 400) or
a network error, `2` a usage or workspace problem such as a missing variable.

**Open the app** on the workspace (from the repository checkout):

```sh
cargo run -p dispatcher-app -- path/to/my-api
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

Variables resolve from `--var`, then `.dispatcher/local.toml`, then secrets,
then the environment, then the manifest. An unresolved variable fails the send
and names every missing variable; Dispatcher never sends `{{token}}` literally.
Saves keep your comments and key order. Full details:
[ARCHITECTURE.md §5](ARCHITECTURE.md#5-workspace-file-format).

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

## Use in CI

In CI there is no keychain, so secrets come from `DISPATCHER_SECRET_<NAME>`
environment variables (the name uppercased). A GitHub Actions job that runs a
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

### Import and export cURL and HAR

```sh
pbpaste | dispatch import curl --folder users     # a browser's "Copy as cURL (bash)"
dispatch import curl -- curl -X POST https://api.example.com/users -d '{"name":"Ada"}'
dispatch import har session.har --host api.example.com --content-type json
dispatch export curl users/create-user            # {{variables}} kept as written
dispatch export curl users/create-user --resolve --env dev   # filled in, secrets shown as ••••
```

Credentials in imports (`Authorization`, `Cookie`, API keys) are never written
to request files: they become `{{variables}}` such as `Bearer {{token}}`, and
the command lists them. Add `--secret-env dev` to store the values in the
keychain as the `dev` environment's secrets. HAR imports skip static assets
and repeated requests by default. Unsupported cURL options are reported as
warnings.

In M2 the same registry is exposed over MCP, so any MCP-capable agent gets
these actions as tools, with an approval policy and an audit log for every
non-UI caller.

## Agent

The built-in agent works on your workspaces through the same actions. Reads run
at once; anything that writes or touches the network waits for your approval.

```sh
dispatch agent login                    # store an Anthropic API key in the keychain (or: ant auth login, ANTHROPIC_API_KEY)
dispatch agent status                   # which credential would be used (never the value)
dispatch agent "add a health check request"   # one turn; `dispatch agent` alone opens a REPL
echo "summarize users/" | dispatch agent      # the prompt from stdin
dispatch agent --session 3f2a… "now send it"   # continue a session (dispatch agent sessions | show <id>)
```

```text
$ dispatch agent "Add a health check request"
I'll create it.
→ request.create {"method":"GET","name":"Health","url":"{{base_url}}/health"}
? agent:3f2a… wants request.create {"method":"GET","name":"Health","url":"{{base_url}}/health"}
Allow request.create? [y]es once / [s]ession / [n]o: y
✓ ok: {"id":"health","request":{…},"revision":"6690abfb2f47e928"}
Created the health request.
end_turn · 1 tool call · 1624 in / 58 out tokens · session 3f2a…
continue with `dispatch agent --session 3f2a…`
```

Answer text goes to stdout and everything else to stderr; `--json` prints only
the final result. The agent uses the daemon (and starts it), so the app and
`dispatch approvals` see its approvals too. Exit codes: 0 done, 1 refused or
failed, 2 usage or no credentials, 130 Ctrl-C.

## Prompts, evals and the MCP inspector

Prompts are TOML files in the workspace, so they live in git next to your
requests. Run them, compare models, and gate CI on evals:

```toml
# prompts/triage.toml
name = "Triage"
model = "claude-sonnet-5-5"
system = "You triage support tickets for {{product}}."

[[messages]]
role = "user"
content = "Ticket: {{ticket}}"
```

```sh
dispatch prompt run triage --var ticket="I was charged twice"   # streams; stats on stderr
dispatch prompt compare triage --var ticket=hi --model claude-haiku-5-5 --model claude-opus-5-5
dispatch eval run triage          # evals/triage.toml: cases + assertions; exit 1 when it fails
dispatch mcp inspect github       # an external MCP server's tools, resources, prompts
dispatch mcp inspect github --call search_repositories --args '{"query": "dispatcher"}'
```

Every run records the request body, response, tokens, latency and each tool
call (`dispatch prompt run --json`). Credentials are the agent's (`ant auth
login`, `ANTHROPIC_API_KEY` or `dispatch agent login`). Formats and
assertions: [ARCHITECTURE.md §8d](ARCHITECTURE.md#8d-ai-module-prompts-comparison-evals-mcp-inspector-m5).

## Use with Claude Code

Dispatcher is an MCP server, so Claude Code can use your workspaces as tools:

```sh
dispatch mcp config --client claude-code   # prints the snippet below for your install
claude mcp add dispatcher -- dispatch mcp
```

or in `.mcp.json` at the project root:

```json
{
  "mcpServers": {
    "dispatcher": { "type": "stdio", "command": "dispatch", "args": ["mcp"] }
  }
}
```

Claude Code's writes and sends wait for your approval. Answer them in the app,
or keep a terminal approval console open:

```sh
dispatch approvals watch    # prompts for each request: [y]es once / [s]ession / [n]o
dispatch approvals          # list what's pending; allow <id> [--session] | deny <id> | grants | revoke <id>
```

Rules in `policy.toml` can allow trusted actions up front
([ARCHITECTURE.md §8b](ARCHITECTURE.md#8b-agents-approvals-and-mcp-m2)).
Agents and MCP clients can never answer approvals or write stored secrets.

## Browser extension

The Chrome extension connects your browser to Dispatcher (Chrome, Chromium,
Brave and Edge on macOS and Linux):

- **Capture** the XHR/fetch requests a page makes and save them as workspace
  requests. Cookies, tokens and other credentials are masked before they are
  stored.
- **Cookie sync** for sites you allow: their cookies go into your OS keychain,
  never into workspace files or logs.
- **In-page requests**: `mode = "in_page"` sends a request with `fetch` from
  inside an open tab of the site, with that tab's session.

```sh
cd extension && pnpm install && pnpm build   # then chrome://extensions → Developer mode → Load unpacked → extension/dist
dispatch browser install                     # register the native-messaging host
dispatch daemon start                        # the extension talks to the daemon
dispatch browser status

dispatch browser in-page allow app.example.com     # or use the extension's popup
dispatch browser cookies allow example.com
dispatch browser capture start --domain api.example.com
dispatch browser capture list
dispatch browser capture save c3 --folder captured
```

Only you can allow a site; agents and MCP clients ask for approval before they
capture, sync cookies or send in-page requests, unless you allow them on a site
with `dispatch browser agents allow <domain>`. Everything they do in the browser
is audited. See [ARCHITECTURE.md §8c](ARCHITECTURE.md#8c-browser-bridge-m3).

## Containers

Dispatcher sees the Docker-compatible engines on your machine (Docker Desktop,
OrbStack, colima, Rancher Desktop, Podman, `DOCKER_HOST` and Docker contexts)
and drives them through the same actions as everything else, so the app, the
CLI, the agent and MCP clients can all list, inspect, start, stop and follow
your containers:

```sh
dispatch containers engines                 # what was found; * marks the default
dispatch containers ls -a                   # like docker ps -a (--json, --project, --label)
dispatch containers logs -f api             # follow until Ctrl-C or the container stops
dispatch containers exec db -- psql -U app -c 'select 1'   # exits with the command's code
dispatch containers run postgres:17 --name pg -p 5432:5432 -e POSTGRES_PASSWORD=dev
dispatch containers stop pg && dispatch containers rm pg
dispatch images pull redis:7                # with layer progress
```

In the app, ⌘⇧C opens the Containers panel: the list with each container's
state, Start / Stop / Restart, logs that follow as they're written, and the
inspect JSON.

`--engine NAME` picks another engine; `containers.toml` in the config
directory sets the default or adds remote ones. Agents and MCP clients can
read containers and logs freely, but starting, stopping, removing, exec, run
and pulls wait for your approval, and `container.inspect` masks environment
values that look like credentials. Details:
[ARCHITECTURE.md §8e](ARCHITECTURE.md#8e-containers-m6).

## Roadmap

| Milestone | Scope |
|-----------|-------|
| **M1** ✅ | Workspace format, action registry, HTTP direct mode, `dispatch` CLI and daemon, desktop app with editor, response viewer and command palette |
| M2 | Agent panel; MCP server (expose actions) and client (consume tools) |
| **M3** ✅ | cURL/HAR import, Chrome extension: capture, cookie sync, in-page requests |
| M4 | Impersonated mode (browser TLS/HTTP2 fingerprints), CDP agent-driven browsing |
| **M5** ✅ | AI module: prompt playground, model comparison, tool-call inspection, evals, MCP inspector |
| **M6** ✅ | Containers module (Docker/Podman): engine discovery, `container.*`/`image.*` actions, CLI, app panel |
| M7 | Stable WASM component plugin API |

Impersonated and in-page modes are meant for your own applications and for
authorized testing. See [CHANGELOG.md](CHANGELOG.md) for what shipped and
[ARCHITECTURE.md](ARCHITECTURE.md) for the design.

## Contributing

Contributions are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md) (dev
setup, crate boundaries, DCO sign-off) and the
[good first issues](https://github.com/keanuharrell/dispatcher/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22).
Report security problems privately, as described in [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this work, as defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.
