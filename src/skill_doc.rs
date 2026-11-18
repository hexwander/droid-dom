pub const DROIDDOM_SKILL_GUIDE: &str = r#"---
name: droiddom
description: Operate connected Android devices (API 29-37) via a sub-10ms semantic @ref DOM bridge, transparent 60fps desktop overlay, and built-in ADB device toolkit.
---

# DroidDOM Usage Guide

`droiddom` provides semantic `@ref` UI inspection, low-latency input injection, a per-pixel transparent desktop mirror, and standard ADB device management in a single binary.

## 1. Execution Mode (`visual` vs `headless`)

For interactive desktop sessions, start `visual` mode so the user can observe actions on the live overlay and take over if needed (use `headless` for unattended or background runs):

```bash
droiddom mode visual
droiddom mode status
# Switch to zero-UI headless mode: droiddom mode headless
```

## 2. Launching Apps, URLs & System Settings (`open`)

`droiddom open <http/https URL>` automatically selects a Chromium or System-WebView browser (`Chrome`, `Edge`, `Brave`, `Via`, `Firefox`) so web pages expose structured `@ref` links and `href` targets in `snapshot` instead of falling into stripped vendor browser cores:

```bash
droiddom open "https://news.ycombinator.com"
droiddom open settings          # settings, wifi, bluetooth, display, sound, battery, apps, about, developer
droiddom open calculator        # Resolves installed package by keyword
droiddom open org.telegram.messenger
```

## 3. Observing UI State (`snapshot` & `screenshot`)

```bash
droiddom snapshot --wake        # Z-order-culled @ref tree (Native, Compose, Flutter, WebView)
droiddom snapshot --diff        # Delta against previous snapshot
droiddom snapshot --cdp         # Splice live Chrome DevTools Protocol sockets
droiddom screenshot out.jpg     # In-memory SurfaceFlinger screenshot for Canvas, games, maps, or CAPTCHAs
```

## 4. Interacting with `@ref` Nodes

Pass `--label` to display concise action text next to the overlay pointer:

```bash
droiddom click 10 --label "Open article"
droiddom click 10 --long --label "Long press item"
droiddom type 22 "search query" --label "Fill search input"
droiddom scroll 6 forward --label "Scroll list"
droiddom swipe 540 1800 540 600 260 --label "Swipe up"
droiddom tap 540 1200 --label "Tap coordinates"
droiddom key 4 --label "Back"   # 4=BACK, 3=HOME, 66=ENTER, 187=RECENTS
```

*(Pass `-s <serial>` before the subcommand when multiple devices are attached.)*

## 5. Device, Package, Clipboard, File & Wi-Fi Commands

```bash
# Packages & processes
droiddom app list [filter]      # Third-party packages (--all for system)
droiddom app current            # Foreground package & Activity
droiddom app info <pkg>
droiddom app stop <pkg>         # am force-stop
droiddom app clear <pkg>        # pm clear
droiddom app install <app.apk>  # adb install -r -g

# Clipboard (UTF-8 text)
droiddom clipboard get
droiddom clipboard set "Verification code: 482910"

# File transfer (refreshes MediaScanner automatically for images/video)
droiddom file push ./image.jpg
droiddom file pull /sdcard/Download/report.pdf ./
droiddom file ls /sdcard/Download

# Wireless ADB & system diagnostics
droiddom wifi enable
droiddom sys notifications      # Expand notification shade (`sys collapse` to close)
droiddom sys logcat --crash -n 60
droiddom sys prop ro.product.model
```

## 6. Human Handoff (`handoff` / `resume`)

Pause execution on CAPTCHA, 2FA, biometric, or payment screens:

```bash
droiddom handoff "Complete verification on phone, then click Resume"
```

If a command returns `[DROID_USER_IN_CONTROL]`, stop issuing actions until the user clicks **Resume** (or runs `droiddom resume`).
"#;
