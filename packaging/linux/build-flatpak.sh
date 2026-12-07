#!/usr/bin/env bash
# Build an x86_64 .flatpak bundle under target/packages/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PKG_DIR="$(cd "$(dirname "$0")" && pwd)"
OUT_DIR="$ROOT/target/packages"
STAGE_DIR="$OUT_DIR/stage-flatpak"
BUILD_DIR="$OUT_DIR/flatpak-build"
REPO_DIR="$OUT_DIR/flatpak-repo"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"

command -v flatpak >/dev/null 2>&1 || {
    echo "flatpak is required on PATH to build a Flatpak bundle" >&2
    exit 1
}

# Pick an installed Platform runtime so local bundling works offline without
# pulling a separate SDK.
RUNTIME=""
RUNTIME_VER=""
for candidate in \
    "org.freedesktop.Platform:25.08" \
    "org.freedesktop.Platform:26.08" \
    "org.gnome.Platform:50" \
    "org.gnome.Platform:49" \
    "org.gnome.Platform:51"; do
    rt="${candidate%%:*}"
    ver="${candidate##*:}"
    if flatpak info "$rt//$ver" >/dev/null 2>&1; then
        RUNTIME="$rt"
        RUNTIME_VER="$ver"
        break
    fi
done
if [ -z "$RUNTIME" ]; then
    echo "No supported Flatpak Platform runtime installed (checked org.freedesktop.Platform 25.08/26.08, org.gnome.Platform 49/50/51)" >&2
    exit 1
fi
echo "==> Using Flatpak runtime $RUNTIME//$RUNTIME_VER"

"$PKG_DIR/stage.sh" "$STAGE_DIR" /app

rm -rf "$BUILD_DIR" "$REPO_DIR"
flatpak build-init "$BUILD_DIR" com.kerryhatcher.meetrs "$RUNTIME" "$RUNTIME" "$RUNTIME_VER"
mkdir -p "$BUILD_DIR/files"
cp -a "$STAGE_DIR/app/." "$BUILD_DIR/files/"

flatpak build-finish "$BUILD_DIR" \
    --share=ipc \
    --socket=wayland \
    --socket=fallback-x11 \
    --device=dri \
    --filesystem=xdg-run/pipewire-0 \
    --persist=.meetrs \
    --command=meetrs-gui

flatpak build-export "$REPO_DIR" "$BUILD_DIR"
BUNDLE_OUT="$OUT_DIR/meetrs-${VERSION}-x86_64.flatpak"
rm -f "$BUNDLE_OUT"
flatpak build-bundle "$REPO_DIR" "$BUNDLE_OUT" com.kerryhatcher.meetrs
echo "Built $BUNDLE_OUT"
