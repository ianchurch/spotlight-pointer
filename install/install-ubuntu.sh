#!/usr/bin/env bash
set -euo pipefail

# Spotlight Pointer — One-command installer for Ubuntu / Debian (Wayland & X11)
# Supports both prebuilt GitHub Release tarballs (no Rust required) and source builds.
#
# Usage:
#   bash install/install-ubuntu.sh              # install (prebuilt if present, else build)
#   bash install/install-ubuntu.sh --autostart  # also start automatically on login
#   bash install/install-ubuntu.sh --uninstall  # remove completely

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
APP_DIR="${REPO_DIR}/app"
BIN_DEST="/usr/local/bin/spotlight-pointer"
UDEV_DEST="/etc/udev/rules.d/70-logitech-spotlight.rules"
OLD_UDEV_DEST="/etc/udev/rules.d/99-logitech-spotlight.rules"
DESKTOP_DEST="/usr/share/applications/spotlight-pointer.desktop"
ICON_DEST="/usr/share/icons/hicolor/256x256/apps/spotlight-pointer.png"
AUTOSTART_DIR="${HOME}/.config/autostart"
AUTOSTART_DEST="${AUTOSTART_DIR}/spotlight-pointer.desktop"

AUTOSTART=false
UNINSTALL=false

for arg in "$@"; do
    case "$arg" in
        --autostart) AUTOSTART=true ;;
        --uninstall) UNINSTALL=true ;;
        -h|--help)
            echo "Usage: $0 [--autostart] [--uninstall]"
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

if [ "$UNINSTALL" = true ]; then
    echo "Uninstalling Spotlight Pointer..."
    sudo rm -f "$BIN_DEST" "$UDEV_DEST" "$OLD_UDEV_DEST" "$DESKTOP_DEST" "$ICON_DEST"
    rm -f "$AUTOSTART_DEST"
    sudo udevadm control --reload-rules || true
    sudo udevadm trigger || true
    echo "Done. Spotlight Pointer has been removed."
    exit 0
fi

# Detect prebuilt binary (GitHub Release archive) vs source checkout
BIN_SRC=""
ICON_SRC=""
UDEV_SRC=""
DESKTOP_SRC=""

if [ -f "${SCRIPT_DIR}/spotlight-pointer" ]; then
    BIN_SRC="${SCRIPT_DIR}/spotlight-pointer"
    ICON_SRC="${SCRIPT_DIR}/icon.png"
    UDEV_SRC="${SCRIPT_DIR}/70-logitech-spotlight.rules"
    DESKTOP_SRC="${SCRIPT_DIR}/spotlight-pointer.desktop"
else
    echo "==> Checking Ubuntu build dependencies..."
    if command -v apt-get >/dev/null 2>&1; then
        sudo apt-get update -qq
        sudo apt-get install -y \
            build-essential \
            pkg-config \
            libudev-dev \
            libgtk-3-dev \
            libxcb-render0-dev \
            libxcb-shape0-dev \
            libxcb-xfixes0-dev \
            libxkbcommon-dev \
            libwayland-dev \
            libgl1-mesa-dev
    fi

    if ! command -v cargo >/dev/null 2>&1; then
        echo "==> Rust not found; installing rustup..."
        curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
        # shellcheck disable=SC1091
        source "${HOME}/.cargo/env"
    fi

    echo "==> Building release binary..."
    TARGET_ROOT="${CARGO_TARGET_DIR:-${APP_DIR}/target}"
    (cd "$APP_DIR" && cargo build --release)
    BIN_SRC="${TARGET_ROOT}/release/spotlight-pointer"
    ICON_SRC="${APP_DIR}/assets/icon.png"
    UDEV_SRC="${SCRIPT_DIR}/70-logitech-spotlight.rules"
    DESKTOP_SRC="${SCRIPT_DIR}/spotlight-pointer.desktop"
fi

echo "==> Installing binary to ${BIN_DEST}..."
sudo install -m 755 "$BIN_SRC" "$BIN_DEST"

if [ -f "$UDEV_SRC" ]; then
    echo "==> Installing Logitech Spotlight udev rules..."
    sudo rm -f "$OLD_UDEV_DEST"
    sudo install -m 644 "$UDEV_SRC" "$UDEV_DEST"
    sudo udevadm control --reload-rules
    sudo udevadm trigger --subsystem-match=hidraw
fi

echo "==> Installing app icon and desktop launcher..."
if [ -f "$ICON_SRC" ]; then
    sudo install -Dm 644 "$ICON_SRC" "$ICON_DEST"
fi
if [ -f "$DESKTOP_SRC" ]; then
    sudo install -m 644 "$DESKTOP_SRC" "$DESKTOP_DEST"
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    sudo gtk-update-icon-cache -f -t /usr/share/icons/hicolor || true
fi

if [ "$AUTOSTART" = true ] && [ -f "$DESKTOP_SRC" ]; then
    echo "==> Enabling autostart on login..."
    mkdir -p "$AUTOSTART_DIR"
    sed 's|^Exec=.*|Exec=/usr/local/bin/spotlight-pointer|' \
        "$DESKTOP_SRC" > "$AUTOSTART_DEST"
fi

echo ""
echo "Installation complete!"
echo "  - Run from terminal: spotlight-pointer --panel"
echo "  - Test remote live:  spotlight-pointer --test-remote"
echo "  - Note: If your Spotlight was already connected via Bluetooth, toggle Bluetooth"
echo "    or press a button once after udev reload so the new permissions take effect."
echo "  - Wayland note: Laser Pointer, live PipeWire Magnifier, Clock, and GNOME display"
echo "    detection work natively on Ubuntu Wayland. On first Magnifier use, approve"
echo "    Ubuntu's one-time Share Screen dialog (with 'Remember this selection' checked)."
