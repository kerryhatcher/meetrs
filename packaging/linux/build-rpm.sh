#!/usr/bin/env bash
# Build an x86_64 .rpm package under target/packages/.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PKG_DIR="$(cd "$(dirname "$0")" && pwd)"
OUT_DIR="$ROOT/target/packages"
STAGE_DIR="$OUT_DIR/stage-rpm"
TOPDIR="$OUT_DIR/rpmbuild"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n 1)"

"$PKG_DIR/stage.sh" "$STAGE_DIR" /usr

rm -rf "$TOPDIR"
mkdir -p "$TOPDIR"/{BUILD,RPMS,SOURCES,SPECS,SRPMS,BUILDROOT}

SPEC="$TOPDIR/SPECS/meetrs.spec"
cat > "$SPEC" <<EOF
%define debug_package %{nil}
%define _binary_payload w2.zstdio

Name:           meetrs
Version:        $VERSION
Release:        1
Summary:        Meeting recorder with local Whisper transcription
License:        MIT OR Apache-2.0
URL:            https://github.com/kerryhatcher/meetrs
BuildArch:      x86_64
AutoReqProv:    no
Requires:       pipewire-libs, vulkan-loader

%description
Captures microphone and system audio into synchronized chunks split on natural
pauses and transcribes each chunk locally using whisper.cpp. Includes both the
meetrs CLI/TUI and meetrs-gui desktop app.

%install
rm -rf %{buildroot}
mkdir -p %{buildroot}
cp -a "$STAGE_DIR"/* %{buildroot}/

%files
/usr/bin/meetrs
/usr/bin/meetrs-gui
/usr/share/applications/com.kerryhatcher.meetrs.desktop
/usr/share/icons/hicolor/*/apps/com.kerryhatcher.meetrs.*
/usr/share/metainfo/com.kerryhatcher.meetrs.metainfo.xml
EOF

if [ -d "$STAGE_DIR/usr/lib/meetrs" ]; then
    echo "/usr/lib/meetrs" >> "$SPEC"
fi

rpmbuild --define "_topdir $TOPDIR" -bb "$SPEC"
RPM_OUT="$OUT_DIR/meetrs-${VERSION}-1.x86_64.rpm"
cp -f "$TOPDIR/RPMS/x86_64/meetrs-${VERSION}-1.x86_64.rpm" "$RPM_OUT"
echo "Built $RPM_OUT"
