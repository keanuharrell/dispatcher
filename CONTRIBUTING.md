# Contributing to Dispatcher

Thanks for helping! Dispatcher is early (Milestone 1 just landed), so small,
focused pull requests are the easiest to review and merge.

Before changing anything structural, read [ARCHITECTURE.md](ARCHITECTURE.md).
It records the design decisions and the reasons behind them. When a decision
changes, update it in the same pull request.

## Development setup

1. Install [rustup](https://rustup.rs). The toolchain is pinned in
   `rust-toolchain.toml` (Rust 1.100.0), and rustup installs it the first time
   you run `cargo` in the repository.
2. On Linux, install the GPUI system packages, plus cmake and libclang for
   BoringSSL (the impersonated send mode, on by default in the CLI and app):

   ```sh
   sudo apt-get install -y build-essential pkg-config libfontconfig-dev \
     libwayland-dev libxkbcommon-dev libxcb1-dev libxkbcommon-x11-dev libvulkan1 \
     cmake clang libclang-dev
   ```

   On macOS, install cmake (`brew install cmake`); nothing else is needed:
   gpui uses runtime shaders, so the Xcode Metal Toolchain isn't required.
   Without cmake, build with `--no-default-features` (no impersonated mode).
3. Build and run:

   ```sh
   cargo run -p dispatcher-cli -- --help                        # the `dispatch` CLI
   cargo run -p dispatcher-app -- tests/fixtures/basic          # the desktop app on a fixture workspace
   cargo run -p dispatcher-cli -- daemon run -v                 # the daemon in the foreground, with logs
   ```

## Before you open a pull request

Run all three; CI runs the same on Linux and macOS:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests never touch your real keychain or network: they use the in-memory or mock
secret store, `DISPATCHER_SECRETS=env`, and `wiremock`. CLI tests run with
`--no-daemon`.

Commits are small and focused, with an imperative subject line ("Add
request.to_curl action", not "Added ..."). If a change needs a design note,
update `ARCHITECTURE.md` in the same commit.

## Crate boundaries

These are enforced in review (see [CLAUDE.md](CLAUDE.md) for the full list):

| crate | what it is | may depend on |
|---|---|---|
| `dispatcher-core` | workspace model, TOML I/O, interpolation, action registry, events, `SecretStore` / `Transport` / `Entitlements` traits | no other workspace crate; no UI, no HTTP client, no tokio runtime (only `tokio::sync`) |
| `dispatcher-http` | transports, installed into core's `Transports` service | core |
| `dispatcher-protocol` | daemon wire protocol, `Backend` trait, server loop, client | core |
| `dispatcher-host` | composition root: registry with every first-party module, tokio runtime | core, http, protocol |
| `dispatcher-daemon` | the daemon process (lock, socket, file watcher, job GC, idle exit) | host, protocol |
| `dispatcher-cli`, `dispatcher-app` | thin clients | host, protocol (and core types for rendering) |

The rules that matter most:

- **All mutation goes through actions.** If the UI or CLI needs to change
  something and no action does it, add the action first (`noun.verb` id, input
  and output structs deriving `schemars::JsonSchema`, a `SideEffect`). That
  keeps the CLI, the agent and MCP at parity with the UI.
- **Clients don't reimplement behavior.** The CLI and the app invoke actions
  through a `Backend`.
- **`gpui-component` stays inside `crates/dispatcher-app/src/ui/`.** It churns
  weekly, so the blast radius stays small.
- **Secrets** never appear in workspace files, logs, `Debug` output or action
  outputs; wrap them in `Secret`.
- **Workspace writes** go through `toml_edit` and preserve the user's comments
  and key order.
- **Errors:** `thiserror` in libraries, `ActionError` at the action boundary,
  `anyhow` only in binaries. No `unwrap()`/`expect()` outside tests, except for
  invariants with a comment explaining why.

## Sign your commits (DCO)

Dispatcher uses the [Developer Certificate of Origin](https://developercertificate.org)
instead of a CLA. Sign off every commit to certify that you wrote it or
otherwise have the right to submit it under the project's licenses:

```sh
git commit -s -m "Add request.to_curl action"
```

This adds a `Signed-off-by: Your Name <you@example.com>` trailer. To sign off
commits you already made: `git rebase --signoff main`.

Unless you explicitly state otherwise, any contribution you intentionally submit
for inclusion is dual licensed under MIT or Apache-2.0, as described in the
[README](README.md#license), without any additional terms or conditions.

## Picking up a good first issue

1. Browse [good first issues](https://github.com/keanuharrell/dispatcher/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22)
   (or [help wanted](https://github.com/keanuharrell/dispatcher/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22)
   for bigger ones). The `area:*` labels say which crate is involved.
2. Comment on the issue to say you're taking it, so two people don't do the same
   work. If you go quiet for a couple of weeks, someone else may pick it up.
3. Each issue lists the files to start from, acceptance criteria and a hint for
   the test. Ask questions on the issue; partial or draft pull requests are
   welcome.
4. Open the pull request with `Closes #<number>` in the description.

Larger features (anything labelled `M2` or later, or that changes the workspace
format or wire protocol) should start with a short design discussion on the
issue first.

## Reporting bugs and security issues

Use the [issue forms](https://github.com/keanuharrell/dispatcher/issues/new/choose)
for bugs and feature requests. Report security problems privately, as described
in [SECURITY.md](SECURITY.md).
