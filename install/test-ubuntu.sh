#!/usr/bin/env bash
set -euo pipefail

# Spotlight Pointer — Ubuntu dev/test helper script
# Works from any directory: ensures udev rules & release binary are ready,
# lists connected Logitech HID devices & displays, and runs remote/GUI tests.
#
# Usage:
#   ./install/test-ubuntu.sh            # setup udev, list devices, interactive menu
#   ./install/test-ubuntu.sh --remote   # setup udev, list devices, run --test-remote
#   ./install/test-ubuntu.sh --run      # setup udev, list devices, launch GUI (--panel)
#   ./install/test-ubuntu.sh --x11      # launch GUI via XWayland (A/B test vs Wayland)
#   ./install/test-ubuntu.sh --list     # setup udev and list devices only
#   ./install/test-ubuntu.sh --rebuild  # force cargo build --release first

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
APP_DIR="${REPO_DIR}/app"
TARGET_ROOT="${CARGO_TARGET_DIR:-${APP_DIR}/target}"
BIN="${TARGET_ROOT}/release/spotlight-pointer"
UDEV_SRC="${SCRIPT_DIR}/70-logitech-spotlight.rules"
UDEV_DEST="/etc/udev/rules.d/70-logitech-spotlight.rules"
OLD_UDEV_DEST="/etc/udev/rules.d/99-logitech-spotlight.rules"

MODE=""
REBUILD=false

for arg in "$@"; do
    case "$arg" in
        --remote|--run|--x11|--list) MODE="$arg" ;;
        --rebuild) REBUILD=true ;;
        -h|--help)
            sed -n '3,14p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

# 1. Install / update udev rule if needed (must be numbered < 73 for systemd uaccess ACLs)
if [ ! -f "$UDEV_DEST" ] || ! cmp -s "$UDEV_SRC" "$UDEV_DEST" || [ -f "$OLD_UDEV_DEST" ]; then
    echo "==> Installing Logitech Spotlight udev rule (requires sudo)..."
    sudo rm -f "$OLD_UDEV_DEST"
    sudo install -m 644 "$UDEV_SRC" "$UDEV_DEST"
    sudo udevadm control --reload-rules
    sudo udevadm trigger --subsystem-match=hidraw
    echo "    udev rule installed and triggered."
else
    echo "==> udev rule already installed and up to date."
fi

# 2. Build release binary if missing or --rebuild requested
if [ "$REBUILD" = true ] || [ ! -x "$BIN" ]; then
    echo "==> Building release binary..."
    (cd "$APP_DIR" && cargo build --release)
fi

# 3. Show detected devices and displays
echo ""
echo "==> Detecting Logitech HID devices & displays..."
"$BIN" --list-devices

if [ "$MODE" = "--list" ]; then
    exit 0
fi

# 4. Choose action if not specified by flag
if [ -z "$MODE" ]; then
    echo ""
    echo "What would you like to test?"
    echo "  1) Live remote test (--test-remote)"
    echo "  2) Launch app on native session (--panel)"
    echo "  3) Launch app via XWayland (WINIT_UNIX_BACKEND=x11)"
    echo "  q) Quit"
    read -r -p "Select [1/2/3/q]: " choice
    case "$choice" in
        1) MODE="--remote" ;;
        2) MODE="--run" ;;
        3) MODE="--x11" ;;
        *) exit 0 ;;
    esac
fi

echo ""
case "$MODE" in
    --remote)
        echo "==> Starting live remote test (Ctrl+C to exit)..."
        exec "$BIN" --test-remote
        ;;
    --run)
        echo "==> Launching Spotlight Pointer (${XDG_SESSION_TYPE:-unknown})..."
        exec "$BIN" --panel
        ;;
    --x11)
        echo "==> Launching Spotlight Pointer via XWayland (WINIT_UNIX_BACKEND=x11)..."
        exec env WINIT_UNIX_BACKEND=x11 "$BIN" --panel
        ;;
esac
