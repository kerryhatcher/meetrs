#!/usr/bin/env bash
# Build an x86_64 AppImage under target/packages/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PKG_DIR="$(cd "$(dirname "$0")" && pwd)"
OUT_DIR="$ROOT/target/packages"
APPDIR="$OUT_DIR/AppDir"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"

command -v appimagetool >/dev/null 2>&1 || {
    echo "appimagetool is required on PATH to build an AppImage" >&2
    exit 1
}

"$PKG_DIR/stage.sh" "$APPDIR" /usr

cp "$PKG_DIR/com.kerryhatcher.meetrs.desktop" "$APPDIR/com.kerryhatcher.meetrs.desktop"
cp "$PKG_DIR/com.kerryhatcher.meetrs.svg" "$APPDIR/com.kerryhatcher.meetrs.svg"
cp "$ROOT/assets/icons/256x256.png" "$APPDIR/com.kerryhatcher.meetrs.png"
cp "$ROOT/assets/icons/256x256.png" "$APPDIR/.DirIcon"

cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ "$(basename "${ARGV0:-$0}")" = "meetrs" ]; then
    exec "$HERE/usr/bin/meetrs" "$@"
fi
if [ "${1:-}" = "--cli" ]; then
    shift
    exec "$HERE/usr/bin/meetrs" "$@"
fi
exec "$HERE/usr/bin/meetrs-gui" "$@"
EOF
chmod 0755 "$APPDIR/AppRun"

OUT="$OUT_DIR/meetrs-${VERSION}-x86_64.AppImage"
rm -f "$OUT"
if [ ! -w /dev/fuse ]; then
    export APPIMAGE_EXTRACT_AND_RUN=1
fi
ARCH=x86_64 appimagetool --no-appstream "$APPDIR" "$OUT"
chmod 0755 "$OUT"
echo "Built $OUT"
