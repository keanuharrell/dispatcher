#!/usr/bin/env bash
# Renders the Homebrew cask and formula for a release.
#
#   packaging/homebrew/render.sh VERSION SHA_DIR OUT_DIR
#
# SHA_DIR holds the release's .sha256 files ("<sha256>  <file>"):
#   Dispatcher-VERSION-universal.dmg.sha256
#   dispatch-VERSION-<target>.tar.gz.sha256 for the four targets below
# Writes OUT_DIR/Casks/dispatcher.rb and OUT_DIR/Formula/dispatch.rb (the
# layout of the keanuharrell/homebrew-tap repository). Fails if a checksum is
# missing, so a tap never points at an asset the release doesn't have.
set -euo pipefail

if [[ $# -ne 3 ]]; then
  sed -n '2,11p' "$0" >&2
  exit 2
fi
version=$1 sha_dir=$2 out_dir=$3
here="$(cd "$(dirname "$0")" && pwd)"

[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]] ||
  { echo "not a version: $version" >&2; exit 2; }

# sha FILE_NAME: the checksum recorded for FILE_NAME in SHA_DIR.
sha() {
  local file="$sha_dir/$1.sha256" value
  [[ -f "$file" ]] || { echo "missing $file" >&2; exit 1; }
  value="$(awk '{ print $1; exit }' "$file")"
  [[ "$value" =~ ^[0-9a-f]{64}$ ]] || { echo "no sha256 in $file" >&2; exit 1; }
  echo "$value"
}

dmg_sha="$(sha "Dispatcher-$version-universal.dmg")"
cli_args=()
for target in aarch64-apple-darwin x86_64-apple-darwin \
  aarch64-unknown-linux-gnu x86_64-unknown-linux-gnu; do
  placeholder="SHA256_$(tr 'a-z-' 'A-Z_' <<<"$target")"
  cli_args+=(-e "s/@$placeholder@/$(sha "dispatch-$version-$target.tar.gz")/g")
done

mkdir -p "$out_dir/Casks" "$out_dir/Formula"
# Drop the two-line template header.
sed -e '/^# Template:/,/^# and the release workflow/d' \
  -e "s/@VERSION@/$version/g" -e "s/@DMG_SHA256@/$dmg_sha/g" \
  "$here/Casks/dispatcher.rb" >"$out_dir/Casks/dispatcher.rb"
sed -e '/^# Template:/,/^# and the release workflow/d' \
  -e "s/@VERSION@/$version/g" "${cli_args[@]}" \
  "$here/Formula/dispatch.rb" >"$out_dir/Formula/dispatch.rb"

if grep -n '@[A-Z0-9_]*@' "$out_dir/Casks/dispatcher.rb" "$out_dir/Formula/dispatch.rb"; then
  echo "unfilled placeholders above" >&2
  exit 1
fi
echo "$out_dir/Casks/dispatcher.rb"
echo "$out_dir/Formula/dispatch.rb"
