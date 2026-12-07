#!/usr/bin/env bash
# Generate PNG desktop icons, raw RGBA window icon, and synced packaging SVG
# from assets/meetrs-logo.svg using ImageMagick.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SVG="$ROOT/assets/meetrs-logo.svg"
ICON_DIR="$ROOT/assets/icons"
GUI_ASSETS="$ROOT/crates/meetrs-gui/assets"

command -v magick >/dev/null 2>&1 || {
    echo "magick (ImageMagick) is required to generate icons" >&2
    exit 1
}

mkdir -p "$ICON_DIR" "$GUI_ASSETS"

for size in 16 32 48 64 128 256 512; do
    magick -background none -density 512 "$SVG" \
        -resize "${size}x${size}" \
        "PNG32:$ICON_DIR/${size}x${size}.png"
done

# Raw 64x64 8-bit RGBA for iced::window::icon::from_rgba
magick -background none -density 512 "$SVG" \
    -resize 64x64 -depth 8 \
    "RGBA:$GUI_ASSETS/icon-64.rgba"

cp "$SVG" "$ROOT/packaging/linux/com.kerryhatcher.meetrs.svg"
echo "Generated icons in $ICON_DIR and $GUI_ASSETS/icon-64.rgba"
