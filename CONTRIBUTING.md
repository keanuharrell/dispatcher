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
2. On Linux, install the GPUI system packages:

   ```sh
   sudo apt-get install -y build-essential pkg-config libfontconfig-dev \
     libwayland-dev libxkbcommon-dev libxcb1-dev libxkbcommon-x11-dev libvulkan1
   ```

   On macOS nothing else is needed: gpui uses runtime shaders, so the Xcode
   Metal Toolchain isn't required.

   The impersonated send mode is a non-default cargo feature
   (`--features impersonate`, ARCHITECTURE.md §6). It builds BoringSSL from
   source, so it also needs cmake and libclang (`cmake clang libclang-dev` on
   Linux, `brew install cmake` on macOS). CI builds and tests it in its own job.
3. Build and run:

   ```sh
   cargo run -p dispatcher-cli -- --help                        # the `dispatch` CLI
   cargo run -p dispatcher-app -- tests/fixtures/basic          # the desktop app on a fixture workspace
   cargo run -p dispatcher-cli -- daemon run -v                 # the daemon in the foreground, with logs
   ```

## Before you open a pull request

**Title it as a [Conventional Commit](https://www.conventionalcommits.org/).**
Pull requests are squash-merged and the title becomes the commit on `main`,
from which release-plz picks the next version and writes `CHANGELOG.md`. A
check fails until the title fits: `feat: …`, `fix: …`, `perf: …`,
`refactor: …`, `revert: …`, `docs: …`, `test: …`, `ci: …`, `build: …`,
`chore: …` or `style: …`, with any scope (`fix(browser): keep cookies on
reload`) and `!` for a breaking change (`feat!: …`). Commits inside your
branch can say whatever helps you; keep them small, with an imperative
subject line. Don't edit `CHANGELOG.md` or the version: the release PR does.

Pull requests merge through GitHub's merge queue: once approved, use "Merge
when ready" (or `gh pr merge --auto --squash`). The queue re-runs CI on your
change merged with the latest `main` and merges it only if that passes.

Run all three; CI runs the same on Linux and macOS:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Tests never touch your real keychain or network: they use the in-memory or mock
secret store, `DISPATCHER_SECRETS=env`, and `wiremock`. CLI tests run with
`--no-daemon`.

**What CI runs.** Each workflow starts with a `changes` job
(`dorny/paths-filter`) and skips the rest when nothing relevant changed;
skipped checks count as passing. Rust inputs (`crates/`, `tests/`, the Cargo
and toolchain files) run `CI` (fmt, clippy and tests on Linux and macOS) and,
in `Site`, the reference drift check and the site build, since doc comments
become pages. Site inputs (`site/`, `brand/`, `scripts/docs-export.sh`) run
only the site build (plus the drift check if `site/generated/` or the export
script changed). A change to Markdown docs outside `site/` runs nothing heavy.

