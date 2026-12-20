# Spotlight Pointer

A lightweight, rock-solid open-source replacement for Logitech Presentation on **Windows** and **Linux (Ubuntu — Wayland & X11)**.

- **Zero mouse hijacking:** Talks HID++ 2.0 (`0x1B04` divert + `rawXY`) directly to your Logitech Spotlight over **Bluetooth LE** or **USB receiver**, so holding the top pointer button never moves or clicks your OS mouse cursor.
- **Laser Dot & Live Magnifier:** Hold the top button to show & move; release to hide completely while **remembering the last position** for the next press. Choose **Fuzzy** (soft laser edges, no border), **Solid**, or **White Border**, plus configurable dot size/color and magnifier size/zoom (`1.5x–4.0x`).
- **Always-on-Top Draggable Digital Clock:** Stays above PowerPoint, LibreOffice Impress, Google Slides, and other apps without stealing focus. Drag it anywhere on screen (position is saved automatically) and **double-click the clock** anytime to bring up Settings, even when minimized to the system tray.
- **Instant mode switching & native slide control:** Double-press the top button to switch between **Laser Pointer** and **Magnifier**. Next / Back buttons stay native HID arrow keys.
- **Smart Projector & Multi-Monitor Support:** Defaults to **Auto (Projector)** — automatically detects external **Crestron** and other projectors by EDID name over TVs and built-in laptop screens while keeping the Digital Clock on your primary laptop display. Also supports **All Displays** mode for seamless cross-monitor movement.
- **Zero-CPU System Tray & Sleep/Wake Recovery:** On Windows, closing Settings destroys the GUI window (`0%` idle CPU in the tray), and automatic `WM_POWERBROADCAST` + BLE reconnect recovery keeps the remote working across laptop standby and Bluetooth sleep.

---

## Install on Windows

### Option A: Prebuilt Release (recommended — no Rust required)
1. Download `spotlight-pointer-windows-x86_64.zip` from [GitHub Releases](https://github.com/ianchurch/spotlight-pointer/releases) and extract it.
2. Run `spotlight-pointer.exe` directly (portable), **or** install to `%LOCALAPPDATA%\SpotlightPointer\` with a Start Menu shortcut:

```powershell
powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -DisableLogiPresentation
```

*(Add `-AutoStart` if you also want it to start automatically at Windows login. To uninstall: `.\install-windows.ps1 -Uninstall`.)*

> **Windows SmartScreen note:** Because release binaries are not currently Authenticode code-signed, Windows may show *"Windows protected your PC"* on first run. Click **More info → Run anyway** (you can verify integrity against `SHA256SUMS.txt` on the Releases page, or build from source below).

### Option B: Build from Source
```powershell
powershell -ExecutionPolicy Bypass -File .\install\install-windows.ps1 -DisableLogiPresentation
```

---

## Install on Ubuntu / Debian Linux (Wayland & X11)

### Option A: Debian `.deb` Package (recommended)
Download the `.deb` from [GitHub Releases](https://github.com/ianchurch/spotlight-pointer/releases) and install:

```bash
sudo apt install ./spotlight-pointer_*_amd64.deb
```

This installs `/usr/bin/spotlight-pointer`, the desktop launcher/icon, and the udev rule (`/etc/udev/rules.d/70-logitech-spotlight.rules`) so no `sudo` is needed to talk to your Spotlight remote.

### Option B: Prebuilt Tarball or Build from Source
```bash
bash install/install-ubuntu.sh           # add --autostart for login start, --uninstall to remove
```

> **Bluetooth udev tip:** If your Spotlight was already paired before installing, toggle Bluetooth off/on or press a button once after install so the new `/dev/hidraw*` udev permissions apply.

### Ubuntu Wayland vs. X11 Notes
- **Wayland (Ubuntu 24.04 / 26.04 GNOME default):**
  - HID++ 2.0 remote control (Bluetooth LE & USB), native 32-bit ARGB click-through Laser Pointer & Magnifier overlays (above fullscreen slides without stealing focus), draggable Clock, and GNOME Mutter multi-monitor / EDID projector detection all work out of the box.
  - **Live Magnifier on Wayland:** Uses `xdg-desktop-portal` ScreenCast + PipeWire (`gstreamer1.0-pipewire`, preinstalled on Ubuntu Desktop). On first use (or via **Enable Live Magnifier** in Settings), approve Ubuntu's one-time **Share Screen** prompt with **Remember this selection** checked—future launches reconnect silently with zero popups. Use **Switch Screen** in Settings if you later plug into an external projector. (On wlroots compositors with `grim`, silent capture also works automatically.)
- **X11 (Xorg):** Native 32-bit ARGB multi-monitor / `All Displays` overlay and instantaneous `x11rb` live Magnifier capture out of the box with no portal prompt.

---

## Controls

| Action | Remote / Mouse |
| --- | --- |
| Show & move Laser Pointer / Magnifier | Hold **Top button** on Spotlight (or Middle Mouse / `F9` test fallback) |
| Hide overlay (position remembered) | Release **Top button** |
| Switch Laser Pointer ↔ Magnifier | **Double-press Top button** or Tray right-click |
| Next / Previous slide | **Next / Back buttons** on Spotlight |
| Open / hide Settings window | Click red dot in System Tray, or **double-click the Clock** |
| Move Clock overlay | Click & drag the Clock anywhere on screen (position saved) |
| Open diagnostic log | Settings → Remote → **Open Log**, or Tray right-click → **Open Diagnostic Log** |
| Quit | Settings → **Quit** or Tray right-click → **Quit** |

## Diagnostics

```bash
spotlight-pointer --list-devices            # list connected Logitech HID devices & displays
spotlight-pointer --test-remote             # live console test of button press/release & gyro
```

Diagnostic logs are automatically written (and rotated at 512 KB) to:
- **Windows:** `%APPDATA%\SpotlightPointer\spotlight-pointer.log`
- **Linux:** `~/.config/spotlight-pointer/spotlight-pointer.log`

---

## Disclaimer

This is an independent open-source project licensed under the [MIT License](LICENSE). It is **not affiliated with, endorsed by, or sponsored by Logitech**. *Logitech* and *Spotlight* are trademarks of Logitech Europe S.A.
