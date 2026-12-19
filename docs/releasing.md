# Releasing Dispatcher

A release is a `v*` tag, and you don't push it yourself: you merge the
release PR that release-plz keeps open (below), and release-plz tags the
merge. The tag starts `.github/workflows/release.yml`, which builds, signs,
notarizes and publishes everything:

| Asset | Built by |
| --- | --- |
| `Dispatcher-<version>-universal.dmg` | `scripts/bundle-mac.sh` (macOS job): `Dispatcher.app` with `dispatcher-app` and `dispatch`, universal (arm64 + x86_64), Developer ID signed, notarized and stapled |
| `dispatch-<version>-{aarch64,x86_64}-apple-darwin.tar.gz` | `scripts/bundle-mac.sh` (signed, notarized) |
| `dispatch-<version>-{aarch64,x86_64}-unknown-linux-gnu.tar.gz` | the Linux job (built on Ubuntu 22.04, glibc 2.35+) |
| `<asset>.sha256` | next to each asset above (`shasum -c` format) |
| `SHA256SUMS` | the release job, from the `.sha256` files |

The install script, `site/public/install.sh` (served at
`https://dispatche.rs/install`), builds the download URL
`releases/download/v<version>/dispatch-<version>-<target>.tar.gz` and its
`.sha256` itself (falling back to the release's `SHA256SUMS`), and finds the latest version through the
`releases/latest` redirect. Renaming an asset, a target or the `v` tag
prefix breaks it: change the script in the same commit. It skips
prereleases unless run with `--version`.

The tap job then updates `windlass-rs/homebrew-tap` (`Casks/dispatcher.rb`,
`Formula/dispatch.rb`), so `brew upgrade` picks the release up.

## What gets published

| Tag | Signing secrets | Result |
| --- | --- | --- |
| `v0.2.0` | present | Published release; tap updated |
| `v0.2.0-rc.1` (any `-suffix`) | present | Published prerelease; tap **not** updated |
| any | absent | Ad-hoc signed build, **draft** release with a warning; tap not updated (Gatekeeper blocks an unnotarized app after a download) |
| manual run, `dry_run` on (default) | either | Builds and uploads the artifacts to the workflow run only |

Every release also carries the browser extension's Chrome Web Store zip;
stable ones are uploaded to the store when the `CWS_*` secrets exist (see
"Chrome Web Store").

Stable releases are published, not drafted, because the cask and formula point
at the release's download URLs, which 404 while a release is a draft. A
manual run with `dry_run` off publishes only when started on a tag.

## How a release happens

1. **PR titles are Conventional Commits.** PRs are squash-merged and the PR
   title becomes the commit on `main`, so `.github/workflows/pr-title.yml`
   checks it: `feat: …`, `fix(browser): …`, `feat!: …` (breaking), or
   `perf`, `refactor`, `revert`, `docs`, `test`, `ci`, `build`, `chore`,
   `style`. Any scope is allowed. Commits inside the branch aren't checked.
   PRs land through the merge queue (`gh pr merge --auto --squash` or "Merge
   when ready"), which re-tests each one against the latest `main`.
2. **release-plz keeps one release PR open.** On every push to `main`,
   `.github/workflows/release-plz.yml` opens or updates `chore: release
   vX.Y.Z` (config: `release-plz.toml`). It bumps `version` in
   `[workspace.package]` of the root `Cargo.toml` (every crate inherits it)
   and `Cargo.lock`, and adds a `## [X.Y.Z](compare link) - YYYY-MM-DD`
   section to the root `CHANGELOG.md` under `## [Unreleased]`, built from the
   commits since the last `v*` tag. No crate gets a changelog of its own.
3. **Merging it releases.** release-plz pushes the tag `vX.Y.Z` with
   `RELEASE_PLZ_TOKEN`, which starts `release.yml`; its release notes are
   that changelog section. release-plz publishes nothing to crates.io and
   creates no GitHub Release (release.yml does, with the assets).

What counts:

- A commit belongs to a crate when it changes files packaged with it: under
  `crates/<name>/`, or the root `README.md`, which every crate includes.
  All crates are one version group: a change in any of them bumps the shared
  version, and the changelog lists commits from all of them.
- Only `feat`, `fix`, `perf`, `refactor` and `revert` commits (or any `!`
  breaking one of those) open a release PR. `docs`, `chore`, `ci`, `test`,
  `build` and `style` don't, and only `docs` commits that touch a crate
  are listed in the changelog (when a release happens anyway). Changes
  only to other files (`docs/`, the site, the extension, CI) never release
  and aren't listed.

### Version bumps while we're at 0.x

release-plz follows Cargo's reading of semver, where the first non-zero
number is the major one:

| Commits since the last tag | 0.x (now) | from 1.0 |
| --- | --- | --- |
| a breaking change (`feat!:`, `fix!:`, a `BREAKING CHANGE:` footer) | minor: 0.1.3 → 0.2.0 | major |
| `feat` | patch: 0.1.3 → 0.1.4 | minor |
| `fix`, `perf`, `refactor`, `revert` | patch | patch |

To pick a version yourself (1.0.0, a minor bump for a big feature, or a
prerelease such as `0.2.0-rc.1`), merge a PR that sets `version` in
`[workspace.package]` (and `Cargo.lock`, via `cargo check`), titled e.g.
`chore: set version 0.2.0`. release-plz keeps a version set by hand when it
is higher than the last tag, and the release PR follows it. release.yml
publishes a `-suffix` version as a prerelease.

### First release (v0.1.0)

release-plz takes the last version from `v*` tags, and there is none yet, so
the first one is tagged by hand; until then the release-PR job only prints a
notice. `CHANGELOG.md` already has a `## [0.1.0]` section above the
milestone notes, and release.yml's notes for 0.1.0 are everything down to
the end of the file.

1. Add the date to the heading (`## [0.1.0] - YYYY-MM-DD`) in a PR titled
   `chore: release v0.1.0` and merge it.
2. Tag the merge and push the tag:
   ```sh
   git switch main && git pull
   git tag -a v0.1.0 -m "Dispatcher 0.1.0"
   git push origin v0.1.0
   ```
3. Watch and verify as below. From then on release-plz proposes every
   release.

## Checklist

1. **Before merging the release PR.** Check the version and read the
   changelog section; reword entries on the PR's branch if needed (the
   section is regenerated if another PR lands on `main` before you merge,
   so edit just before merging). CI runs on the release PR too.
2. **Local bundle (optional).** `scripts/bundle-mac.sh --native-only` builds
   an ad-hoc signed app and DMG in `target/bundle/` in a few minutes.
3. **Dry run (optional).** Actions, Release, Run workflow, on `main` with
   `dry_run` checked; download the artifacts and try the DMG.
4. **Merge** the release PR (squash, through the merge queue, like every
   PR). The Release-plz run on the merge pushes the tag; it fails loudly if
   `RELEASE_PLZ_TOKEN` is missing.
5. **Watch the Release run.** Notarization usually takes a few minutes,
   sometimes much longer (the script waits up to 30 minutes).
6. **Verify.**
   ```sh
   brew trust windlass-rs/tap   # once per machine (Homebrew 7)
   brew update && brew upgrade --cask dispatcher || brew install --cask windlass-rs/tap/dispatcher
   dispatch --version
   spctl --assess --type execute -vv /Applications/Dispatcher.app   # "source=Notarized Developer ID"
   ```
   On Linux: `brew trust windlass-rs/tap && brew install windlass-rs/tap/dispatch && dispatch --version`.

A failed release: delete the release and the tag (`gh release delete v0.2.0
--cleanup-tag`), merge the fix, then tag the new `main` by hand (`git tag -a
v0.2.0 -m "Dispatcher 0.2.0" && git push origin v0.2.0`); release-plz only
tags when its own release PR is merged. If it opened a release PR for the
same version in the meantime, close it. If the tap was already updated, the
next successful run overwrites it.

## Secrets

Add them in GitHub: `windlass-rs/dispatcher`, Settings, Secrets and variables,
Actions, New repository secret. `RELEASE_PLZ_TOKEN` is required for
automated releases; every other one is optional, and what's missing is
skipped with a warning.

| Secret | Used for |
| --- | --- |
| `APPLE_CERTIFICATE_P12` | Developer ID Application certificate and private key, base64-encoded `.p12` |
| `APPLE_CERTIFICATE_PASSWORD` | the password of that `.p12` |
| `APPLE_SIGNING_IDENTITY` | optional: the identity name, e.g. `Developer ID Application: Your Name (TEAMID)`; found in the `.p12` when unset |
| `APPLE_API_KEY_P8`, `APPLE_API_KEY_ID`, `APPLE_API_ISSUER` | notarization with an App Store Connect API key (preferred) |
| `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD` | notarization with an Apple ID instead |
| `RELEASE_PLZ_TOKEN` | release-plz: opening the release PR and pushing the `v*` tag so that release.yml runs |
| `HOMEBREW_TAP_TOKEN` | pushing to `windlass-rs/homebrew-tap` |
| `CWS_CLIENT_ID`, `CWS_CLIENT_SECRET`, `CWS_REFRESH_TOKEN` | Chrome Web Store API: OAuth client and refresh token (see "Chrome Web Store") |
| `CWS_EXTENSION_ID`, `CWS_PUBLISHER_ID` | the store item's id and the publisher id, for the upload URL |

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

### Release-plz token

A tag or PR created with the workflow's own `GITHUB_TOKEN` starts no other
workflow, so release.yml would never run on the tag (and CI not on the
release PR). release-plz uses this token instead, and the Release-plz
workflow fails if it is missing rather than push a tag nothing builds.

A fine-grained personal access token:

1. GitHub, Settings, Developer settings, Personal access tokens,
   Fine-grained tokens, Generate new token. Resource owner `windlass-rs`
   (the organization must allow fine-grained tokens: Organization settings,
   Personal access tokens), Repository access "Only select repositories":
   `windlass-rs/dispatcher`.
2. Repository permissions: **Contents: Read and write** and **Pull
   requests: Read and write** (Metadata: Read is added automatically).
   Pick an expiry and put a reminder in your calendar; an expired token
   shows up as a failed Release-plz run.
3. `gh secret set RELEASE_PLZ_TOKEN` and paste it.

The release PR and the tag are authored by the token's owner. To keep them
apart from your account, use a GitHub App instead: create one with Contents
and Pull requests read and write (no webhook), install it on
`windlass-rs/dispatcher`, store its id and private key as secrets, and in
`release-plz.yml` mint the token with `actions/create-github-app-token`
and pass its output as `GITHUB_TOKEN` (and change the token check to look
for the app's secrets). The repository setting "Allow GitHub Actions to
create and approve pull requests" isn't needed either way.

### Homebrew tap token

A fine-grained personal access token limited to `windlass-rs/homebrew-tap`
with **Contents: Read and write**; see `packaging/homebrew/README.md`, which
also covers creating the tap repository.

## Chrome Web Store

Every release attaches `dispatcher-extension-<version>.zip` (and its
`.sha256`): the extension built by `pnpm build:store --version <version>`,
without the manifest `key`. Chrome versions are numeric, so a prerelease
`0.2.0-rc.1` is packaged as version `0.2.0` with `version_name`
`0.2.0-rc.1`; only stable releases are sent to the store. The store
refuses an upload whose version isn't higher than the published one.

Build it locally with `cd extension && pnpm install && pnpm build:store`.

### First submission (by hand, once)

The API can't create an item, so the first version is uploaded in the
dashboard:

1. Register a Chrome Web Store developer account at
   <https://chrome.google.com/webstore/devconsole> (one-time 5 USD fee;
   the Google account needs 2-step verification). Fill in the publisher
   name and contact email, and verify the email.
2. **New item**: upload `dispatcher-extension-<version>.zip` from the
   latest release (or a local `pnpm build:store`).
3. Fill in the tabs from `extension/store/listing.md`:
   - **Store listing**: description, category (Developer Tools), language,
     the 128 px icon (`extension/store/icon-128.png`), the small promo tile
     (`extension/store/promo-tile-440x280.png`), at least one 1280×800
     screenshot (the listing says what to capture), homepage
     <https://dispatche.rs> and support URL (GitHub issues).
   - **Privacy**: single purpose, one justification per permission, remote
     code "No", the data-usage checkboxes and the three certifications, and
     the privacy policy URL <https://dispatche.rs/privacy/>.
   - **Distribution**: public (or unlisted for the first round), all
     regions, free.
4. **Submit for review.** Reviews take from a day to a few weeks; the
   optional host permission keeps the extension out of the broad-host
   in-depth review.
5. **Done.** The item id is `cjggagjjhddnbcmflnhbbcfefbmchclf` (on the
   item's **Package** tab). It is the store id in
   `crates/dispatcher-browser/src/wire.rs`:

   ```rust
   pub const STORE_EXTENSION_ID: Option<&str> = Some("cjggagjjhddnbcmflnhbbcfefbmchclf");
   ```

   and the app's Chrome Web Store button opens
   <https://chromewebstore.google.com/detail/cjggagjjhddnbcmflnhbbcfefbmchclf>
   (`WEB_STORE_URL` in `crates/dispatcher-app/src/settings/mod.rs`), which
   is live once the first review passes. Releases from then on allow and
   trust the store build without flags; older ones need
   `dispatch browser install --extension-id cjggagjjhddnbcmflnhbbcfefbmchclf`
   (or `DISPATCHER_EXTENSION_IDS`). Check with `dispatch browser status`,
   which lists the connected extension's id.
6. Add the `CWS_*` secrets below for automatic uploads.

### API secrets (automatic uploads)

With all five `CWS_*` secrets, the `chrome-web-store` job of
`release.yml` uploads each stable, signed release's zip (never a draft)
and submits it for review
(Chrome Web Store API v2). Without them it is skipped with a notice, and
the zip is uploaded by hand in the dashboard (**Package**, **Upload new
package**, then **Submit for review**). A refused submission (for example
while the previous version is still in review) is a warning on the run,
not a failure: the zip is uploaded, so submit it in the dashboard.

1. In the Google Cloud console, create a project (any name) and enable the
   **Chrome Web Store API**.
2. **OAuth consent screen**: user type External, an app name and the
   contact emails; no scopes; add your Google account as a test user.
   Publish the app to "In production" (a refresh token for an app in
   "Testing" expires after 7 days; an unverified app is fine for your own
   account).
3. **Credentials**, **Create credentials**, **OAuth client ID**, type
   **Web application**, with the authorized redirect URI
   `https://developers.google.com/oauthplayground`. Keep the client id and
   secret.
4. In the [OAuth 2.0 Playground](https://developers.google.com/oauthplayground),
   settings (gear icon): **Use your own OAuth credentials**, paste the id
   and secret. Authorize the scope
   `https://www.googleapis.com/auth/chromewebstore` while signed in as the
   account that owns the item, then **Exchange authorization code for
   tokens** and copy the refresh token.
5. Store them:

   ```sh
   gh secret set CWS_CLIENT_ID
   gh secret set CWS_CLIENT_SECRET
   gh secret set CWS_REFRESH_TOKEN
   gh secret set CWS_EXTENSION_ID      # the item id from step 5 above
   gh secret set CWS_PUBLISHER_ID      # dashboard, Publisher, Settings
   ```

An API publish keeps the item's current visibility. After changing
visibility in the dashboard, publish once by hand before the API can.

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
