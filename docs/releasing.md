# Releasing Dispatcher

A release is a `v*` tag. `.github/workflows/release.yml` then builds, signs,
notarizes and publishes everything:

| Asset | Built by |
| --- | --- |
| `Dispatcher-<version>-universal.dmg` | `scripts/bundle-mac.sh` (macOS job): `Dispatcher.app` with `dispatcher-app` and `dispatch`, universal (arm64 + x86_64), Developer ID signed, notarized and stapled |
| `dispatch-<version>-{aarch64,x86_64}-apple-darwin.tar.gz` | `scripts/bundle-mac.sh` (signed, notarized) |
| `dispatch-<version>-{aarch64,x86_64}-unknown-linux-gnu.tar.gz` | the Linux job (built on Ubuntu 22.04, glibc 2.35+) |
| `SHA256SUMS` | the release job |

The install script, `site/public/install.sh` (served at
`https://dispatche.rs/install`), builds the download URL
`releases/download/v<version>/dispatch-<version>-<target>.tar.gz` and its
`.sha256` itself, and finds the latest version through the
`releases/latest` redirect. Renaming an asset, a target or the `v` tag
prefix breaks it: change the script in the same commit. It skips
prereleases unless run with `--version`.

The tap job then updates `keanuharrell/homebrew-tap` (`Casks/dispatcher.rb`,
`Formula/dispatch.rb`), so `brew upgrade` picks the release up.

## What gets published

| Tag | Signing secrets | Result |
| --- | --- | --- |
| `v0.2.0` | present | Published release; tap updated |
| `v0.2.0-rc.1` (any `-suffix`) | present | Published prerelease; tap **not** updated |
| any | absent | Ad-hoc signed build, **draft** release with a warning; tap not updated (Gatekeeper blocks an unnotarized app after a download) |
| manual run, `dry_run` on (default) | either | Builds and uploads the artifacts to the workflow run only |

Stable releases are published, not drafted, because the cask and formula point
at the release's download URLs, which 404 while a release is a draft. A
manual run with `dry_run` off publishes only when started on a tag.

## Checklist

1. **Version.** Bump `version` in `[workspace.package]` of the root
   `Cargo.toml` (every crate inherits it) and run `cargo check` so
   `Cargo.lock` follows. The workflow fails early if the tag isn't
   `v<that version>`.
2. **Changelog.** Rename the `## [Unreleased]` section(s) of `CHANGELOG.md`
   to `## [<version>] - YYYY-MM-DD`. The release notes are that section
   (the heading must start with `## [<version>]`); without one they link to
   the changelog.
3. **Checks.** `cargo fmt --all`, `cargo clippy --workspace --all-targets --
   -D warnings`, `cargo test --workspace`; the extension's `pnpm typecheck`
   and `pnpm test` if it changed.
4. **Local bundle (optional).** `scripts/bundle-mac.sh --native-only` builds
   an ad-hoc signed app and DMG in `target/bundle/` in a few minutes.
5. **Dry run (optional).** Actions, Release, Run workflow, on `main` with
   `dry_run` checked; download the artifacts and try the DMG.
6. **Commit, tag, push.**
   ```sh
   git commit -am "Release 0.2.0"
   git tag -a v0.2.0 -m "Dispatcher 0.2.0"
   git push origin main v0.2.0
   ```
7. **Watch the run.** Notarization usually takes a few minutes, sometimes
   much longer (the script waits up to 30 minutes).
8. **Verify.**
   ```sh
   brew update && brew upgrade --cask dispatcher || brew install --cask keanuharrell/tap/dispatcher
   dispatch --version
   spctl --assess --type execute -vv /Applications/Dispatcher.app   # "source=Notarized Developer ID"
   ```
   On Linux: `brew install keanuharrell/tap/dispatch && dispatch --version`.

A failed release: delete the release and the tag (`gh release delete v0.2.0
--cleanup-tag`), fix, and tag again. If the tap was already updated, the next
successful run overwrites it.

## Secrets

Add them in GitHub: `keanuharrell/dispatcher`, Settings, Secrets and variables,
Actions, New repository secret. Every one is optional; what's missing is
skipped with a warning.

| Secret | Used for |
| --- | --- |
| `APPLE_CERTIFICATE_P12` | Developer ID Application certificate and private key, base64-encoded `.p12` |
| `APPLE_CERTIFICATE_PASSWORD` | the password of that `.p12` |
| `APPLE_SIGNING_IDENTITY` | optional: the identity name, e.g. `Developer ID Application: Your Name (TEAMID)`; found in the `.p12` when unset |
| `APPLE_API_KEY_P8`, `APPLE_API_KEY_ID`, `APPLE_API_ISSUER` | notarization with an App Store Connect API key (preferred) |
| `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD` | notarization with an Apple ID instead |
| `HOMEBREW_TAP_TOKEN` | pushing to `keanuharrell/homebrew-tap` |

### Developer ID Application certificate

You need the Account Holder role (or Admin with access to certificates) in
the Apple Developer Program.

1. On a Mac, Keychain Access, Certificate Assistant, "Request a Certificate
   From a Certificate Authority": your email, "Saved to disk". This creates
   the private key in your login keychain and a `.certSigningRequest` file.
2. [developer.apple.com/account/resources/certificates](https://developer.apple.com/account/resources/certificates/list),
   "+", **Developer ID Application** (not "Apple Development" or "Mac App
   Distribution"), the G2 Sub-CA, upload the request, download the `.cer` and
   double-click it to add it to the login keychain.
3. Keychain Access, My Certificates: expand "Developer ID Application: …" to
   check that the private key is under it, select **both** the certificate and
   the key, right-click, Export 2 items, format "Personal Information Exchange
   (.p12)", with a strong password.
4. Encode it and store the secrets:
   ```sh
   base64 -i DeveloperID.p12 | gh secret set APPLE_CERTIFICATE_P12
   gh secret set APPLE_CERTIFICATE_PASSWORD     # paste the export password
   ```
   Then delete the `.p12` file. Your identity name and team id:
   `security find-identity -v -p codesigning`.

The certificate lasts five years. Signed apps keep working after it expires
because the signatures carry a secure timestamp.

### Notarization: App Store Connect API key (preferred)

1. [appstoreconnect.apple.com/access/integrations/api](https://appstoreconnect.apple.com/access/integrations/api)
   (Users and Access, Integrations, App Store Connect API), Team Keys,
   generate a key with the **Developer** role.
2. Download `AuthKey_<KEYID>.p8` (only possible once). Note the Key ID and the
   Issuer ID shown above the table.
3. Store them:
   ```sh
   gh secret set APPLE_API_KEY_P8 < AuthKey_XXXXXXXXXX.p8
   gh secret set APPLE_API_KEY_ID      # the Key ID
   gh secret set APPLE_API_ISSUER      # the Issuer ID (a UUID)
   ```

### Notarization: Apple ID and app-specific password

1. [account.apple.com](https://account.apple.com), Sign-In and Security,
   App-Specific Passwords, generate one named "dispatcher notarization".
2. Store them:
   ```sh
   gh secret set APPLE_ID              # the Apple ID email
   gh secret set APPLE_TEAM_ID         # 10 characters, from developer.apple.com/account (Membership)
   gh secret set APPLE_APP_PASSWORD    # the app-specific password
   ```

If both are set, the API key wins.

### Homebrew tap token

A fine-grained personal access token limited to `keanuharrell/homebrew-tap`
with **Contents: Read and write**; see `packaging/homebrew/README.md`, which
also covers creating the tap repository.

## Signing and notarizing locally

`scripts/bundle-mac.sh` reads the same variables as the workflow, with the
API key as a file path:

```sh
export APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID)"
export APPLE_API_KEY_PATH=~/keys/AuthKey_XXXXXXXXXX.p8 APPLE_API_KEY_ID=XXXXXXXXXX APPLE_API_ISSUER=…
scripts/bundle-mac.sh
```

Without `APPLE_SIGNING_IDENTITY` everything is ad-hoc signed: it runs on the
machine that built it, but macOS refuses it after a download.
