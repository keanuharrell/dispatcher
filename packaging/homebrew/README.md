# Homebrew templates

Templates for the `windlass-rs/homebrew-tap` repository, which serves
(Homebrew 7 asks you to trust a third-party tap once):

```sh
brew trust windlass-rs/tap
brew install --cask windlass-rs/tap/dispatcher   # Dispatcher.app, and `dispatch` on PATH
brew install windlass-rs/tap/dispatch            # the CLI only (macOS and Linux)
```

| File | What it becomes in the tap |
| --- | --- |
| `Casks/dispatcher.rb` | `Casks/dispatcher.rb`: the app from the universal DMG, linking `Dispatcher.app/Contents/MacOS/dispatch` onto PATH |
| `Formula/dispatch.rb` | `Formula/dispatch.rb`: the prebuilt `dispatch` tarball for the OS and architecture, with shell completions |
| `render.sh` | Fills in `@VERSION@` and the checksums: `render.sh VERSION SHA_DIR OUT_DIR` |

The `tap` job of `.github/workflows/release.yml` runs `render.sh` against the
release's `.sha256` files and pushes the result to the tap's default branch,
for stable signed releases only (docs/releasing.md). Edit the templates here,
never the rendered files in the tap: the next release overwrites them.

The cask and the formula both install `bin/dispatch`, so the cask declares a
conflict with the formula. The formula's completions come from `dispatch
completions <shell>`.

## Bootstrapping the tap (once)

1. Create the public repository `windlass-rs/homebrew-tap` on GitHub (the
   `homebrew-` prefix is what makes `brew tap windlass-rs/tap` work). Give it
   a README and an MIT license; leave it otherwise empty.
2. Create the tap token: GitHub, Settings, Developer settings, Personal access
   tokens, Fine-grained tokens, "Generate new token":
   - Resource owner: `windlass-rs` (the organization must allow fine-grained
     tokens: Organization settings, Personal access tokens); Repository
     access: only `windlass-rs/homebrew-tap`.
   - Repository permissions: **Contents: Read and write** (Metadata: read is
     added automatically). Nothing else.
   - Pick an expiry and put a reminder in your calendar to rotate it.
3. Add it to `windlass-rs/dispatcher`: Settings, Secrets and variables,
   Actions, New repository secret `HOMEBREW_TAP_TOKEN`.
4. Release (docs/releasing.md). The first stable signed release creates
   `Casks/dispatcher.rb` and `Formula/dispatch.rb` in the tap.

To seed the tap by hand instead, download the release's `.sha256` files into
a directory and run:

```sh
packaging/homebrew/render.sh 0.1.0 path/to/sha256-files path/to/homebrew-tap
```

## Checking a rendered file locally

```sh
brew tap windlass-rs/tap
brew trust windlass-rs/tap
brew audit --cask --strict windlass-rs/tap/dispatcher
brew audit --strict windlass-rs/tap/dispatch
brew install --cask windlass-rs/tap/dispatcher && dispatch --version
brew test windlass-rs/tap/dispatch
```
