#!/usr/bin/env bash
# Builds Dispatcher.app, its DMG and the macOS `dispatch` tarballs.
#
# Usage: scripts/bundle-mac.sh [--native-only] [--skip-build] [--no-dmg]
#
#   --native-only  build only the host architecture (fast local runs); the
#                  DMG is then named after that arch instead of "universal"
#   --skip-build   reuse the release binaries already in the target dir
#   --no-dmg       stop after the .app and the tarballs
#
# Outputs, in target/bundle/:
#   Dispatcher.app                              dispatcher-app + dispatch, side by side
#   Dispatcher-<version>-universal.dmg(.sha256) the app and an Applications link
#   dispatch-<version>-<target>.tar.gz(.sha256) one per architecture (scripts/package-cli.sh)
#
# Signing (optional; ad-hoc otherwise, which runs locally but not after a
# download):
#   APPLE_SIGNING_IDENTITY  e.g. "Developer ID Application: Name (TEAMID)",
#                           in an unlocked keychain on the search list
#
# Notarization (optional; needs signing). Either an App Store Connect API key
# (preferred, used in CI):
#   APPLE_API_KEY_PATH      path to the AuthKey_<id>.p8 file
#   APPLE_API_KEY_ID        its key id
#   APPLE_API_ISSUER        the issuer id (UUID) from App Store Connect
# or an Apple ID with an app-specific password:
#   APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD
#
# The version comes from [workspace.package] in Cargo.toml. See
# docs/releasing.md for the whole release flow.
set -euo pipefail

# --- options ----------------------------------------------------------------

native_only=false
skip_build=false
make_dmg=true
for arg in "$@"; do
  case $arg in
    --native-only) native_only=true ;;
    --skip-build) skip_build=true ;;
    --no-dmg) make_dmg=false ;;
    -h | --help)
      sed -n '2,31p' "$0"
      exit 0
      ;;
    *)
      echo "unknown option: $arg (see --help)" >&2
      exit 2
      ;;
  esac
done

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

log() { printf '\033[1m==> %s\033[0m\n' "$*" >&2; }
die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

[[ "$(uname -s)" == Darwin ]] || die "bundle-mac.sh runs on macOS only"

# GPUI's floor, as Zed's. Keep in sync with packaging/macos/Info.plist and the
# cask's `depends_on macos:`. Apple Silicon binaries are 11.0+ regardless.
min_macos=10.15.7
export MACOSX_DEPLOYMENT_TARGET=$min_macos

version="$(awk '
  /^\[workspace\.package\]/ { in_pkg = 1; next }
  /^\[/ { in_pkg = 0 }
  in_pkg && $1 == "version" { gsub(/"/, "", $3); print $3; exit }
' Cargo.toml)"
[[ -n "$version" ]] || die "no version in [workspace.package] of Cargo.toml"

case "$(uname -m)" in
  arm64) host_target=aarch64-apple-darwin ;;
  x86_64) host_target=x86_64-apple-darwin ;;
  *) die "unsupported host architecture $(uname -m)" ;;
esac

if $native_only; then
  targets=("$host_target")
  arch_label=${host_target%%-*}
else
  targets=(aarch64-apple-darwin x86_64-apple-darwin)
  arch_label=universal
fi

target_dir="${CARGO_TARGET_DIR:-$root/target}"
out="$target_dir/bundle"
work="$out/.work"
app="$out/Dispatcher.app"
dmg="$out/Dispatcher-$version-$arch_label.dmg"
entitlements="$root/packaging/macos/entitlements.plist"

identity="${APPLE_SIGNING_IDENTITY:-}"
notarize=none
if [[ -n "${APPLE_API_KEY_PATH:-}" && -n "${APPLE_API_KEY_ID:-}" && -n "${APPLE_API_ISSUER:-}" ]]; then
  notarize=api-key
elif [[ -n "${APPLE_ID:-}" && -n "${APPLE_TEAM_ID:-}" && -n "${APPLE_APP_PASSWORD:-}" ]]; then
  notarize=apple-id
fi
if [[ $notarize != none && -z "$identity" ]]; then
  die "notarization credentials are set but APPLE_SIGNING_IDENTITY is not: Apple only notarizes Developer ID-signed code"
fi

log "Dispatcher $version ($arch_label), targets: ${targets[*]}"
log "signing: ${identity:-ad-hoc}; notarization: $notarize"

# --- build ------------------------------------------------------------------

if ! $skip_build; then
  if command -v rustup >/dev/null; then
    # The toolchain comes from rust-toolchain.toml; it lists no targets.
    rustup target add "${targets[@]}" >&2
  fi
  # Default features: no `impersonate` (BoringSSL) in the shipped binaries
  # (ARCHITECTURE.md §6).
  for target in "${targets[@]}"; do
    log "building $target"
    cargo build --release --locked --target "$target" -p dispatcher-app -p dispatcher-cli
  done
fi

rm -rf "$out"
mkdir -p "$work/bin" "$work/cli"

# Universal (lipo) binaries for the app, or the single native ones.
for bin in dispatcher-app dispatch; do
  inputs=()
  for target in "${targets[@]}"; do
    path="$target_dir/$target/release/$bin"
    [[ -x "$path" ]] || die "missing $path (drop --skip-build?)"
    inputs+=("$path")
  done
  if [[ ${#inputs[@]} -gt 1 ]]; then
    lipo -create -output "$work/bin/$bin" "${inputs[@]}"
  else
    cp "${inputs[0]}" "$work/bin/$bin"
  fi
  log "$bin: $(lipo -archs "$work/bin/$bin")"
done

# --- signing ----------------------------------------------------------------

# sign PATH [IDENTIFIER]: Developer ID with the hardened runtime and a secure
# timestamp (both required for notarization), or ad-hoc.
sign() {
  local path=$1 id=${2:-}
  local args=(--force)
  [[ -n "$id" ]] && args+=(--identifier "$id")
  if [[ -n "$identity" ]]; then
    codesign "${args[@]}" --options runtime --timestamp \
      --entitlements "$entitlements" --sign "$identity" "$path"
  else
    codesign "${args[@]}" --sign - "$path"
  fi
}

# --- Dispatcher.app ---------------------------------------------------------

log "assembling $app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "$work/bin/dispatcher-app" "$app/Contents/MacOS/dispatcher-app"
# The app finds its CLI next to its own executable (dispatcher-app's api.rs,
# find_dispatch) and runs it to start the daemon; the cask links it onto PATH.
install -m 755 "$work/bin/dispatch" "$app/Contents/MacOS/dispatch"
cp brand/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"
sed -e "s/@VERSION@/$version/g" \
  -e "s/@BUILD@/$version/g" \
  -e "s/@MIN_MACOS@/$min_macos/g" \
  packaging/macos/Info.plist >"$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" >/dev/null
printf 'APPL????' >"$app/Contents/PkgInfo"

# Inside out: nested code first, then the bundle (which seals Resources and
# signs the main executable). A stable identifier for `dispatch` keeps its
# designated requirement, and so its keychain access, the same across updates.
sign "$app/Contents/MacOS/dispatch" rs.dispatche.dispatch
sign "$app" rs.dispatche.Dispatcher
codesign --verify --deep --strict "$app"

# --- CLI tarballs -----------------------------------------------------------

for target in "${targets[@]}"; do
  cli="$work/cli/$target/dispatch"
  mkdir -p "$(dirname "$cli")"
  cp "$target_dir/$target/release/dispatch" "$cli"
  sign "$cli" rs.dispatche.dispatch
done

# --- notarization -----------------------------------------------------------

# notarize FILE: submits FILE (zip, dmg or pkg) and waits for the verdict.
notarize() {
  local file=$1
  local auth=()
  case $notarize in
    api-key) auth=(--key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER") ;;
    apple-id) auth=(--apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD") ;;
  esac
  log "notarizing $(basename "$file")"
  local result
  result="$(xcrun notarytool submit "$file" "${auth[@]}" --wait --timeout 30m --output-format json)" || true
  local status id
  status="$(plutil -extract status raw - <<<"$result" 2>/dev/null || echo unknown)"
  id="$(plutil -extract id raw - <<<"$result" 2>/dev/null || echo)"
  if [[ "$status" != Accepted ]]; then
    echo "$result" >&2
    [[ -n "$id" ]] && xcrun notarytool log "$id" "${auth[@]}" >&2 || true
    die "notarization of $(basename "$file") ended with status: $status"
  fi
}

if [[ $notarize != none ]]; then
  # One submission for the app and the bare CLI binaries. Only the app can
  # carry a stapled ticket; Gatekeeper finds the binaries' tickets online.
  submission="$work/notarize"
  mkdir -p "$submission"
  ditto "$app" "$submission/Dispatcher.app"
  ditto "$work/cli" "$submission/cli"
  ditto -c -k --keepParent "$submission" "$work/notarize.zip"
  notarize "$work/notarize.zip"
  xcrun stapler staple "$app"
fi

for target in "${targets[@]}"; do
  "$root/scripts/package-cli.sh" "$version" "$target" "$work/cli/$target/dispatch" "$out" >/dev/null
  log "dispatch-$version-$target.tar.gz"
done

# --- DMG --------------------------------------------------------------------

if $make_dmg; then
  log "creating $(basename "$dmg")"
  stage="$work/dmg"
  mkdir -p "$stage"
  ditto "$app" "$stage/Dispatcher.app"
  if command -v create-dmg >/dev/null; then
    # Optional (brew install create-dmg): a laid-out Finder window.
    create-dmg --volname Dispatcher --volicon brand/AppIcon.icns \
      --window-size 540 360 --icon-size 128 \
      --icon Dispatcher.app 140 170 --app-drop-link 400 170 \
      --hide-extension Dispatcher.app --no-internet-enable \
      "$dmg" "$stage" >&2
  else
    ln -s /Applications "$stage/Applications"
    hdiutil create -volname Dispatcher -srcfolder "$stage" -fs HFS+ \
      -format UDZO -imagekey zlib-level=9 -ov "$dmg" >/dev/null
  fi
  if [[ -n "$identity" ]]; then
    codesign --force --timestamp --sign "$identity" "$dmg"
  fi
  if [[ $notarize != none ]]; then
    notarize "$dmg"
    xcrun stapler staple "$dmg"
  fi
  (cd "$out" && shasum -a 256 "$(basename "$dmg")" >"$(basename "$dmg").sha256")
fi

rm -rf "$work"
log "done: $out"
ls -1 "$out" >&2
