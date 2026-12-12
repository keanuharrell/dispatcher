#!/usr/bin/env bash
# Renders the extension's icons and the store's promo tile from their
# sources (icon.svg, ../../brand/favicon-16.svg, promo-tile.html).
# Needs rsvg-convert (brew install librsvg) and Google Chrome; the promo
# tile's Geist font comes from the site: cd site && pnpm install.
# The PNGs are committed; rerun this only when a source changes.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
ext="$here/.."
brand="$here/../../brand"
icons="$ext/static/icons"
mkdir -p "$icons"

# Toolbar sizes use the full-bleed favicons (16 px has its own drawing);
# 48 and 128 use icon.svg (96 px artwork in a 128 px canvas, as Chrome asks).
rsvg-convert -w 16 -h 16 "$brand/favicon-16.svg" -o "$icons/icon-16.png"
rsvg-convert -w 32 -h 32 "$brand/favicon.svg" -o "$icons/icon-32.png"
rsvg-convert -w 48 -h 48 "$here/icon.svg" -o "$icons/icon-48.png"
rsvg-convert -w 128 -h 128 "$here/icon.svg" -o "$icons/icon-128.png"
cp "$icons/icon-128.png" "$here/icon-128.png"

chrome="${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
if [ ! -f "$ext/../site/node_modules/@fontsource-variable/geist/files/geist-latin-wght-normal.woff2" ]; then
  echo "render.sh: run 'cd site && pnpm install' first (the promo tile uses Geist)" >&2
  exit 1
fi
# A throwaway profile, so a running Chrome isn't joined (it would hang).
profile="$(mktemp -d)"
trap 'rm -rf "$profile"' EXIT
rm -f "$here/promo-tile-440x280.png"
# Chrome may exit non-zero after writing the screenshot: check the file.
"$chrome" --headless --disable-gpu --hide-scrollbars --force-device-scale-factor=1 \
  --no-first-run --no-default-browser-check --user-data-dir="$profile" \
  --allow-file-access-from-files --window-size=440,280 \
  --screenshot="$here/promo-tile-440x280.png" "file://$here/promo-tile.html" 2>/dev/null || true
[ -s "$here/promo-tile-440x280.png" ] || { echo "render.sh: Chrome wrote no screenshot" >&2; exit 1; }
echo "rendered icons into $icons and $here/promo-tile-440x280.png"
