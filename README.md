# Dispatcher

**An AI-native, local-first developer workbench**, written in Rust with [GPUI](https://gpui.rs).

Think Postman, an LLM playground and Docker Desktop in one fast native app, where **everything you can do, an AI agent can do too**.

> Status: early development (Milestone 1). Nothing here is stable yet.

## Why

- **AI-native.** Every capability is a typed action with a JSON schema. The command palette, keybindings, the CLI, the built-in agent and external agents (over MCP) all call the same action registry.
- **Local-first and git-friendly.** A workspace is a folder of readable TOML files you commit next to your code. No account is required, and nothing syncs to a cloud.
- **Secrets stay secret.** Tokens and cookies live in your OS keychain, never in workspace files.
- **Headless core.** Everything works without the UI, so the same requests run in CI with `dispatch run`.
- **Modular.** First-party modules use the same API that plugins will use.
- **Fast.** Native GPU-rendered UI, built to stay smooth with huge responses and log streams.

## A request is just a file

```toml
# requests/users/create-user.toml
name = "Create user"
method = "POST"
url = "{{base_url}}/users"

[[headers]]
name = "Authorization"
value = "Bearer {{token}}"   # `token` is resolved from the OS keychain

[body]
type = "json"
content = '''
{ "name": "Ada" }
'''
```

```sh
dispatch run users/create-user --env dev
```

## Roadmap

| Milestone | Scope |
|-----------|-------|
| **M1** | Workspace format, action registry, HTTP direct mode, `dispatch run` CLI, desktop app with editor, response viewer and command palette |
| M2 | Agent panel; MCP server (expose actions) and client (consume tools) |
| M3 | cURL/HAR import, Chrome extension: capture, cookie sync, in-page requests |
| M4 | Impersonated mode (browser TLS/HTTP2 fingerprints), CDP agent-driven browsing |
| M5 | AI module: prompt playground, model comparison, tool-call inspection, evals, MCP inspector |
| M6 | Containers module (Docker/Podman) |
| M7 | Stable WASM component plugin API |

Impersonated and in-page modes are meant for your own applications and for authorized testing.

## Building

```sh
cargo run -p dispatcher-app      # desktop app
cargo run -p dispatcher-cli      # `dispatch` CLI
```

Building needs the Rust toolchain pinned in `rust-toolchain.toml`, which rustup installs automatically. On Linux, also install the [GPUI system packages](https://gpui.rs/docs/platforms/linux).

See [ARCHITECTURE.md](ARCHITECTURE.md) for the design.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this work, as defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.
