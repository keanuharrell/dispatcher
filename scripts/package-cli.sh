#!/usr/bin/env bash
# Packs one `dispatch` binary as a release tarball, the layout the Homebrew
# formula installs from:
#
#   scripts/package-cli.sh VERSION TARGET BINARY OUT_DIR
#
#   OUT_DIR/dispatch-VERSION-TARGET.tar.gz         dispatch-VERSION-TARGET/{dispatch,LICENSE-*,README.md}
#   OUT_DIR/dispatch-VERSION-TARGET.tar.gz.sha256  "<sha256>  <file name>" (shasum -c format)
#
# Used by scripts/bundle-mac.sh and the Linux job of .github/workflows/release.yml.
set -euo pipefail

if [[ $# -ne 4 ]]; then
  sed -n '2,10p' "$0" >&2
  exit 2
fi
version=$1 target=$2 binary=$3 out_dir=$4
root="$(cd "$(dirname "$0")/.." && pwd)"

name="dispatch-${version}-${target}"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/$name" "$out_dir"
install -m 755 "$binary" "$stage/$name/dispatch"
cp "$root/LICENSE-MIT" "$root/LICENSE-APACHE" "$root/README.md" "$stage/$name/"

out_dir="$(cd "$out_dir" && pwd)"
tarball="$out_dir/$name.tar.gz"
# No macOS extended attributes (._ files) in the archive.
COPYFILE_DISABLE=1 tar -C "$stage" -czf "$tarball" "$name"

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi
}
(cd "$out_dir" && sha256 "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$tarball"
