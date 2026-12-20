<div align="center">

<img src="app/assets/icon.png" alt="Spotlight Pointer icon" width="84" height="84" />

# Spotlight Pointer

**A fast, lightweight, open-source replacement for Logitech Presentation on Windows & Linux.**<br />
Fuzzy laser pointer, live 60 FPS magnifier, and always-on-top draggable clock for Logitech Spotlight remotes — with zero mouse hijacking and zero idle CPU.

[![Release](https://img.shields.io/github/v/release/ianchurch/spotlight-pointer?include_prereleases&style=flat-square&color=d1ee00&labelColor=1b1f27)](https://github.com/ianchurch/spotlight-pointer/releases)
[![CI](https://img.shields.io/github/actions/workflow/status/ianchurch/spotlight-pointer/ci.yml?branch=main&style=flat-square&label=build&labelColor=1b1f27)](https://github.com/ianchurch/spotlight-pointer/actions/workflows/ci.yml)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20(Wayland%20%26%20X11)-38b2f5?style=flat-square&labelColor=1b1f27)](#download--install)
[![License: MIT](https://img.shields.io/badge/license-MIT-82e191?style=flat-square&labelColor=1b1f27)](LICENSE)

[Features](#features) &middot; [Download & Install](#download--install) &middot; [Controls](#controls) &middot; [Supported Remotes](#supported-remotes) &middot; [Troubleshooting](#diagnostics--troubleshooting)

<br />

<img src="docs/screenshots/hero.png" alt="Spotlight Pointer laser dot, 2x live magnifier, draggable clock, and Settings UI" width="920" />

</div>

---

## Why Spotlight Pointer?

Logitech's official Presentation app can be crash-prone on Windows and does not exist on Linux. **Spotlight Pointer** is written in Rust and speaks Logitech's **HID++ 2.0** protocol (`0x1B04` divert + `rawXY`) directly to your remote over **Bluetooth LE** or the **USB receiver**:

- **Your mouse stays yours:** Holding the top pointer button never moves or clicks your OS cursor — you can still use your trackpad or mouse normally at any time.
- **Native slide control:** Next and Back buttons stay standard HID arrow keys and never steal focus from PowerPoint, LibreOffice Impress, Google Slides, or PDF viewers.
- **Built for real lecture halls:** Auto-detects external projectors (including **Crestron** AV systems) by EDID name, survives laptop Modern Standby & Bluetooth sleep, and uses **0% CPU** while idle in the tray.

---

## Features

| Feature | Details |
| --- | --- |
| **Laser Pointer** | Hold top button to show & move; release to hide while remembering the last position. Choose **Fuzzy** (realistic soft laser glow), **Solid**, or **White Border**, with custom size and color. |
| **Live Magnifier** | Double-press the top button to toggle a smooth **1.5×–4.0×** circular magnifier lens (`BitBlt` + `WDA_EXCLUDEFROMCAPTURE` on Windows; `xdg-desktop-portal` + PipeWire on Ubuntu Wayland; `x11rb` on X11). |
| **Draggable Presenter Clock** | Always-on-top digital clock with adjustable size, optional transparent background, 12h/24h, seconds, and saved screen position. **Double-click the clock** anytime to reopen Settings. |
| **Smart Projector Routing** | **Auto (Projector)** automatically routes the pointer to external projectors (Crestron, Epson, Panasonic, etc.) over TVs and laptop screens while keeping the clock on your primary laptop display. Also supports **All Displays** seamless cross-monitor motion. |
| **Zero-CPU Tray & Sleep Recovery** | On Windows, closing Settings destroys the GUI window (`0%` idle CPU in the tray). Automatically recovers from Modern Standby, Bluetooth sleep, and display hotplugs. |

---

## Download & Install

Grab the latest prebuilt release from [**GitHub Releases**](https://github.com/ianchurch/spotlight-pointer/releases):

### Windows (10 / 11)

1. **Recommended — Installer (`.msi`):** Download `spotlight-pointer-*-x86_64.msi` and double-click to install.
   - Installs per-user into `%LOCALAPPDATA%\Programs\Spotlight Pointer\` (**no Administrator password / UAC prompt required**).
   - Creates a **Start Menu → Spotlight Pointer** shortcut and registers cleanly in Windows **Installed Apps** for easy uninstall/upgrades.
2. **Portable (`.zip`):** Download `spotlight-pointer-windows-x86_64.zip`, extract, and run `spotlight-pointer.exe` directly — or run the included PowerShell script to install and optionally disable Logitech's background app:
   ```powershell
   powershell -ExecutionPolicy Bypass -File .\install-windows.ps1 -DisableLogiPresentation
   ```
   *(Add `-AutoStart` to start at login, or `-Uninstall` to remove.)*

<details>
<summary>Windows SmartScreen note & SHA-256 verification</summary>

Because release builds are not currently Authenticode code-signed, Windows may show *"Windows protected your PC"* on first run. Click **More info → Run anyway**, verify against `SHA256SUMS.txt` on the Releases page, or build from source below.

</details>

---

### Linux (Ubuntu / Debian — Wayland & X11)

1. **Recommended — Debian Package (`.deb`):** Download `spotlight-pointer_*_amd64.deb` and install:
   ```bash
   sudo apt install ./spotlight-pointer_*_amd64.deb
   ```
   This installs `/usr/bin/spotlight-pointer`, the desktop launcher/icon, and the udev rule (`/etc/udev/rules.d/70-logitech-spotlight.rules`) so no `sudo` is needed to access your remote.

2. **Prebuilt Tarball (`.tar.gz`):** Extract `spotlight-pointer-linux-x86_64.tar.gz` and run:
   ```bash
   bash install-ubuntu.sh          # add --autostart for login start, or --uninstall to remove
   ```

> **Bluetooth tip:** If your Spotlight was already paired before installing, toggle Bluetooth off/on or press a button once so the new `/dev/hidraw*` udev rule takes effect.

<details>
<summary>Ubuntu Wayland vs. X11 details</summary>

- **Wayland (Ubuntu 24.04 / 26.04 GNOME default):**
  - HID++ 2.0 remote control (Bluetooth LE & USB), native 32-bit ARGB click-through Laser Pointer & Magnifier overlays (above fullscreen slides without stealing focus), draggable Clock, and GNOME Mutter multi-monitor / EDID projector detection all work out of the box.
  - **Live Magnifier on Wayland:** Uses `xdg-desktop-portal` ScreenCast + PipeWire (`gstreamer1.0-pipewire`, preinstalled on Ubuntu Desktop). On first use (or via **Enable Live Magnifier** in Settings), approve Ubuntu's one-time **Share Screen** dialog with **Remember this selection** checked — future launches reconnect silently with zero popups. Use **Switch Screen** in Settings if you later plug into an external projector. (On wlroots compositors with `grim`, silent capture also works automatically.)
- **X11 (Xorg):** Native 32-bit ARGB multi-monitor / `All Displays` overlay and instantaneous `x11rb` live Magnifier capture with no portal prompt.

</details>

<details>
<summary>Build from source (Windows & Ubuntu)</summary>

Requires [Rust](https://rustup.rs/) (`stable`).

- **Windows:**
  ```powershell
  powershell -ExecutionPolicy Bypass -File .\install\install-windows.ps1
  ```
- **Ubuntu / Debian:**
  ```bash
  bash install/install-ubuntu.sh
  ```

</details>

---

## Controls

| Action | Remote / Mouse |
| --- | --- |
| Show & move Laser Pointer / Magnifier | Hold **Top button** on Spotlight *(or Middle Mouse / `F9` test fallback)* |
| Hide overlay *(position remembered)* | Release **Top button** |
| Switch **Laser Pointer ↔ Magnifier** | **Double-press Top button** or Tray right-click |
| Next / Previous slide | **Next / Back buttons** on Spotlight |
| Open / hide Settings | Click red dot in System Tray, or **double-click the Clock** |
| Move Clock overlay | Click & drag the Clock anywhere on screen *(position saved)* |
| Open diagnostic log | **Settings → Remote → Open Log**, or Tray right-click → **Open Diagnostic Log** |
| Quit | **Settings → Quit** or Tray right-click → **Quit** |

---

## Supported Remotes

| Device | Transport | VID:PID | Status |
| --- | --- | --- | --- |
| Logitech Spotlight | Bluetooth LE | `046D:B503` | Tested & verified |
| Logitech Spotlight | USB Receiver | `046D:C53E` | Tested & verified |
| Logitech Spotlight Plus | Bluetooth LE | `046D:B504` | Supported |
| Logitech R500s / R500 Presenter | Bluetooth LE / USB | `046D:B505` / `046D:C53F` | Supported |

---

## Diagnostics & Troubleshooting

```bash
spotlight-pointer --list-devices     # list connected Logitech HID devices & detected displays
spotlight-pointer --test-remote      # live console monitor of button press/release & gyro deltas
```

Rotating diagnostic logs (`512 KB` max) are automatically written to:
- **Windows:** `%APPDATA%\SpotlightPointer\spotlight-pointer.log`
- **Linux:** `~/.config/spotlight-pointer/spotlight-pointer.log`

---

## License & Disclaimer

Licensed under the [MIT License](LICENSE).

This is an independent open-source project and is **not affiliated with, endorsed by, or sponsored by Logitech**. *Logitech* and *Spotlight* are trademarks of Logitech Europe S.A.
