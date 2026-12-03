#!/usr/bin/env bash
set -euo pipefail

# Build native Linux release binaries for q0idmation.
# Usage:
#   ./build-linux.sh            # build release binaries into target/release/
#   ./build-linux.sh --install  # build and install to ~/.local/bin + desktop entries/MIME

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

INSTALL=0
for arg in "$@"; do
    case "$arg" in
        --install) INSTALL=1 ;;
        -h|--help)
            echo "Usage: $0 [--install]"
            echo "  Builds q0editor, q0player, q0runtime, and q0build for Linux."
            echo "  --install  Also install binaries to ~/.local/bin and register .desktop + MIME entries."
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

echo "==> Checking build dependencies"
for cmd in cargo pkg-config; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo "Missing required tool: $cmd" >&2
        exit 1
    fi
done

if ! command -v ffmpeg >/dev/null 2>&1; then
    echo "Note: ffmpeg not found in PATH. MP4 import/export requires ffmpeg + ffprobe at runtime."
fi
if ! command -v wl-paste >/dev/null 2>&1 && ! command -v xclip >/dev/null 2>&1; then
    echo "Note: neither wl-paste nor xclip found. Image clipboard paste requires wl-clipboard (Wayland) or xclip (X11)."
fi

echo "==> Building q0editor, q0player, and q0build (release)"
cargo build --release --locked -p q0editor -p q0player -p q0build

echo "==> Building q0runtime (release)"
cargo build --release --locked -p q0runtime

echo "==> Built binaries:"
ls -lh target/release/q0editor target/release/q0player target/release/q0runtime target/release/q0build

if [ "$INSTALL" -eq 1 ]; then
    BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
    APP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
    MIME_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/mime/packages"
    ICON_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps"

    mkdir -p "$BIN_DIR" "$APP_DIR" "$MIME_DIR" "$ICON_DIR"

    install -m 755 target/release/q0editor "$BIN_DIR/q0editor"
    install -m 755 target/release/q0player "$BIN_DIR/q0player"
    install -m 755 target/release/q0runtime "$BIN_DIR/q0runtime"
    install -m 755 target/release/q0build "$BIN_DIR/q0build"

    install -m 644 linux/q0editor.desktop "$APP_DIR/q0editor.desktop"
    install -m 644 linux/q0player.desktop "$APP_DIR/q0player.desktop"
    install -m 644 linux/q0idmation-mime.xml "$MIME_DIR/q0idmation.xml"

    if command -v python3 >/dev/null 2>&1; then
        python3 - "$ROOT_DIR/installer/assets" "$ICON_DIR" <<'PY' || true
import os, sys
try:
    from PIL import Image
except Exception:
    sys.exit(0)
src_dir, dst_dir = sys.argv[1], sys.argv[2]
for name in ("q0editor", "q0player"):
    ico = os.path.join(src_dir, f"{name}.ico")
    if os.path.isfile(ico):
        img = Image.open(ico)
        img.save(os.path.join(dst_dir, f"{name}.png"), format="PNG")
PY
    fi

    if command -v update-mime-database >/dev/null 2>&1; then
        update-mime-database "${XDG_DATA_HOME:-$HOME/.local/share}/mime" || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$APP_DIR" || true
    fi

    echo "==> Installed to $BIN_DIR and registered desktop/MIME entries."
fi
