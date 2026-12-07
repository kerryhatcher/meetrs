#!/usr/bin/env bash
# Build and stage meetrs (CLI/TUI + GUI) into <stage_dir><prefix> for Linux packaging.
# Usage: stage.sh <stage_dir> [prefix]
#   prefix defaults to /usr (use /app for Flatpak).
#   MEETRS_BUNDLE_CUDA=1|0 overrides auto-detection of nvcc.
set -euo pipefail

STAGE_DIR="${1:?usage: stage.sh <stage_dir> [prefix]}"
PREFIX="${2:-/usr}"
PREFIX="${PREFIX%/}"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PKG_DIR="$(cd "$(dirname "$0")" && pwd)"

find_nvcc() {
    if command -v nvcc >/dev/null 2>&1; then
        command -v nvcc
    elif [ -x /usr/local/cuda/bin/nvcc ]; then
        echo /usr/local/cuda/bin/nvcc
    fi
}

bundle_cuda="${MEETRS_BUNDLE_CUDA:-auto}"
nvcc_bin="$(find_nvcc || true)"
if [ "$bundle_cuda" = "auto" ]; then
    if [ -n "$nvcc_bin" ]; then
        bundle_cuda=1
    else
        bundle_cuda=0
    fi
fi

echo "==> Building Vulkan release binaries (meetrs, meetrs-gui)"
CARGO_TARGET_DIR="$ROOT/target/pkg-vulkan" \
    cargo build --release --locked -p meetrs -p meetrs-gui

if [ "$bundle_cuda" = "1" ]; then
    if [ -z "$nvcc_bin" ]; then
        echo "MEETRS_BUNDLE_CUDA=1 requested, but nvcc was not found" >&2
        exit 1
    fi
    cuda_bin_dir="$(dirname "$nvcc_bin")"
    export PATH="$cuda_bin_dir:$PATH"
    echo "==> Building CUDA+Vulkan release binaries (meetrs, meetrs-gui)"
    CARGO_TARGET_DIR="$ROOT/target/pkg-cuda" \
        cargo build --release --locked --features cuda -p meetrs -p meetrs-gui
fi

rm -rf "$STAGE_DIR"
DEST="$STAGE_DIR$PREFIX"
mkdir -p "$DEST/bin" \
    "$DEST/share/applications" \
    "$DEST/share/icons/hicolor/scalable/apps" \
    "$DEST/share/metainfo"

install -m 0644 "$PKG_DIR/com.kerryhatcher.meetrs.desktop" \
    "$DEST/share/applications/com.kerryhatcher.meetrs.desktop"
install -m 0644 "$PKG_DIR/com.kerryhatcher.meetrs.svg" \
    "$DEST/share/icons/hicolor/scalable/apps/com.kerryhatcher.meetrs.svg"
for size in 16 32 48 64 128 256 512; do
    mkdir -p "$DEST/share/icons/hicolor/${size}x${size}/apps"
    install -m 0644 "$ROOT/assets/icons/${size}x${size}.png" \
        "$DEST/share/icons/hicolor/${size}x${size}/apps/com.kerryhatcher.meetrs.png"
done
install -m 0644 "$PKG_DIR/com.kerryhatcher.meetrs.metainfo.xml" \
    "$DEST/share/metainfo/com.kerryhatcher.meetrs.metainfo.xml"

if [ "$bundle_cuda" = "1" ]; then
    mkdir -p "$DEST/lib/meetrs/vulkan" "$DEST/lib/meetrs/cuda/lib"
    install -m 0755 "$ROOT/target/pkg-vulkan/release/meetrs" "$DEST/lib/meetrs/vulkan/meetrs"
    install -m 0755 "$ROOT/target/pkg-vulkan/release/meetrs-gui" "$DEST/lib/meetrs/vulkan/meetrs-gui"
    install -m 0755 "$ROOT/target/pkg-cuda/release/meetrs" "$DEST/lib/meetrs/cuda/meetrs"
    install -m 0755 "$ROOT/target/pkg-cuda/release/meetrs-gui" "$DEST/lib/meetrs/cuda/meetrs-gui"

    cuda_root="$(cd "$cuda_bin_dir/.." && pwd)"
    cuda_lib_dir=""
    for candidate in "$cuda_root/targets/x86_64-linux/lib" "$cuda_root/lib64"; do
        if [ -e "$candidate/libcudart.so.13" ]; then
            cuda_lib_dir="$candidate"
            break
        fi
    done
    if [ -z "$cuda_lib_dir" ]; then
        echo "Could not find libcudart.so.13 under $cuda_root" >&2
        exit 1
    fi
    for lib in libcudart.so.13 libcublas.so.13 libcublasLt.so.13; do
        cp -L "$cuda_lib_dir/$lib" "$DEST/lib/meetrs/cuda/lib/$lib"
        chmod 0755 "$DEST/lib/meetrs/cuda/lib/$lib"
    done

    for bin_name in meetrs meetrs-gui; do
        cat > "$DEST/bin/$bin_name" <<EOF
#!/usr/bin/env bash
set -euo pipefail
self_dir="\$(cd "\$(dirname "\${BASH_SOURCE[0]}")" && pwd)"
prefix_dir="\$(cd "\$self_dir/.." && pwd)"
libdir="\$prefix_dir/lib/meetrs"

has_host_cuda() {
    for p in /usr/lib64/libcuda.so.1 /usr/lib/x86_64-linux-gnu/libcuda.so.1 /usr/lib/x86_64-linux-gnu/GL/lib/libcuda.so.1; do
        [ -e "\$p" ] && return 0
    done
    ldconfig -p 2>/dev/null | grep -q 'libcuda\.so\.1'
}

if [ -z "\${MEETRS_FORCE_VULKAN:-}" ] && [ -x "\$libdir/cuda/$bin_name" ] && has_host_cuda; then
    export LD_LIBRARY_PATH="\$libdir/cuda/lib\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}"
    exec "\$libdir/cuda/$bin_name" "\$@"
fi
exec "\$libdir/vulkan/$bin_name" "\$@"
EOF
        chmod 0755 "$DEST/bin/$bin_name"
    done
else
    install -m 0755 "$ROOT/target/pkg-vulkan/release/meetrs" "$DEST/bin/meetrs"
    install -m 0755 "$ROOT/target/pkg-vulkan/release/meetrs-gui" "$DEST/bin/meetrs-gui"
fi
