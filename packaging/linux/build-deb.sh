#!/usr/bin/env bash
# Build an amd64 .deb package under target/packages/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PKG_DIR="$(cd "$(dirname "$0")" && pwd)"
OUT_DIR="$ROOT/target/packages"
STAGE_DIR="$OUT_DIR/stage-deb"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"

"$PKG_DIR/stage.sh" "$STAGE_DIR" /usr

mkdir -p "$STAGE_DIR/DEBIAN"
INSTALLED_KB="$(du -sk "$STAGE_DIR/usr" | cut -f1)"

cat > "$STAGE_DIR/DEBIAN/control" <<EOF
Package: meetrs
Version: $VERSION
Section: sound
Priority: optional
Architecture: amd64
Installed-Size: $INSTALLED_KB
Depends: libpipewire-0.3-0 | libpipewire-0.3-0t64, libvulkan1, libstdc++6
Maintainer: Kerry Hatcher <kerryhatcher@users.noreply.github.com>
Homepage: https://github.com/kerryhatcher/meetrs
Description: Meeting recorder with local Whisper transcription
 Captures microphone and system audio into synchronized chunks split on natural
 pauses and transcribes each chunk locally using whisper.cpp. Includes both the
 meetrs CLI/TUI and meetrs-gui desktop app.
EOF

DEB_OUT="$OUT_DIR/meetrs_${VERSION}_amd64.deb"
rm -f "$DEB_OUT"

if command -v dpkg-deb >/dev/null 2>&1; then
    dpkg-deb --root-owner-group --build "$STAGE_DIR" "$DEB_OUT"
else
    WORK="$OUT_DIR/deb-work"
    rm -rf "$WORK"
    mkdir -p "$WORK"
    printf '2.0\n' > "$WORK/debian-binary"
    tar -C "$STAGE_DIR/DEBIAN" --owner=0 --group=0 -czf "$WORK/control.tar.gz" .
    tar -C "$STAGE_DIR" --owner=0 --group=0 --exclude='./DEBIAN' -cf - ./usr \
        | xz -T0 -1 -c > "$WORK/data.tar.xz"
    (cd "$WORK" && ar rcs "$DEB_OUT" debian-binary control.tar.gz data.tar.xz)
fi

echo "Built $DEB_OUT"
