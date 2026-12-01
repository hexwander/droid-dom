---
name: droiddom
description: Operate connected Android devices (API 29-37) via a sub-10ms semantic @ref DOM bridge, GPU-accelerated transparent 60fps desktop overlay, and MCP server / ADB device toolkit.
---

# DroidDOM Usage Guide

`droiddom` provides semantic `@ref` UI inspection, low-latency input injection, a per-device isolated transparent 60fps desktop mirror (portrait and landscape), and an ADB device toolkit over both CLI and MCP stdio.

## 1. Execution Modes (`visual` vs `headless`) & Multi-Device Isolation

Each attached phone gets its own isolated ephemeral overlay port (`--port 0` by default) and per-launch token authentication.

```bash
droiddom mode visual              # Opens transparent GPU-accelerated 60fps desktop overlay
droiddom mode status              # Shows mode, overlay URL, control gate state, and warm ping
droiddom mode headless            # Closes overlay (0% video/GPU cost); keeps <15ms DOM bridge hot
```

- Pass `-s <serial>` before the subcommand (or set `DROIDDOM_SERIAL`) when more than one device is online.
- In MCP sessions, use `android_set_mode` (`"visual"` | `"headless"`). Session-owned Visual Decks shut down automatically when MCP closes.

## 2. Snapshot Grammar, `@ref` Epoch Lifetime & Coordinate Space

### Snapshot Grammar
Each interactive or visible line in `snapshot` / `android_snapshot` uses:

```text
@id [role:flags] "label" -> url #resource_id (cx,cy)
```

The header reports `screen=WxH`, `rot=<deg>`, orientation (`portrait`/`landscape`), `epoch`, and `pkg`.

### `@ref` Lifetime Rules
- Every `@ref` is bound to a monotonic `snapshot_epoch` on the device and scoped separately for CLI vs MCP (overlay X-Ray uses `snapshot_readonly` and never invalidates agent `@ref`s).
- `@ref` IDs expire on the next snapshot or UI navigation. If any action returns `STALE_REF`, re-run `droiddom snapshot` (or `android_snapshot`) before retrying.

### Screenshot vs Physical Pixel Coordinates
- `tap` / `swipe` (`android_tap` / `android_swipe`) ALWAYS take **raw physical display pixels** matching `screen=WxH` in `snapshot` and `physical: WxH` in `screenshot`.
- `screenshot` / `android_screenshot` defaults to `max_width=720` and prints `physical: WxH, image: iw x ih, scale: S, rotation: R`. Divide image pixel coordinates by `scale` before passing them to `tap` or `swipe`.

## 3. Launching Apps, URLs & System Settings (`open` / `android_open`)

`open <http/https URL>` automatically prefers a Chromium or System-WebView browser (`Chrome`, `Edge`, `Brave`, `Via`, `Firefox`, `Samsung Internet`) so pages expose structured `@ref` links and `href` targets:

```bash
droiddom open "https://news.ycombinator.com"
droiddom open settings          # settings, wifi, bluetooth, display, sound, battery, apps, about, developer
droiddom open calculator        # Resolves installed package by keyword
droiddom open org.telegram.messenger
```

## 4. Observing & Interacting (`CLI` & `MCP`)

```bash
# Observe
droiddom snapshot --wake        # Z-order-culled @ref tree (Native, Compose, Flutter, WebView)
droiddom snapshot --diff        # Added (+) and removed (-) delta against previous snapshot
droiddom snapshot --cdp         # Splice live Chrome DevTools Protocol sockets
droiddom screenshot out.jpg     # In-memory screenshot + physical/image/scale/rotation metadata

# Interact (all actions fail loudly on daemon errors or STALE_REF)
droiddom click 10 --label "Open article"
droiddom click 10 --long --label "Long press item"
droiddom type 22 "search query" --clear --submit --label "Search"
droiddom scroll 6 down --label "Scroll list"        # down | up | left | right | forward | backward
droiddom swipe 540 1800 540 600 260 --label "Swipe" # duration clamped 30..5000ms
droiddom tap 540 1200 --label "Tap coordinates"     # physical pixels
droiddom key back --label "Back"                    # enter, back, home, recents, del, esc, tab, space, up/down/left/right or integer
```

### MCP Tools Quick Reference (20 Tools)
- **Perception & Control**: `android_list_devices`, `android_set_mode`, `android_control_status`, `android_open`, `android_snapshot`, `android_screenshot`, `android_click`, `android_type` (`clear`, `submit`), `android_scroll` (`down`/`up`/`left`/`right`/`forward`/`backward`), `android_tap`, `android_swipe`, `android_key` (named or integer), `android_wake`, `android_handoff` (`wait`, `timeout_s`), `android_webview_eval`.
- **Device & ADB**: `android_clipboard`, `android_app` (`clear` wipes ALL app data & logins), `android_file`, `android_wifi_adb`, `android_system`.

## 5. Desktop Overlay Controls (`visual` Mode)

- **GPU & Zero-Idle Power**: Hardware WebCodecs (`prefer-hardware`) + GPU Canvas presentation, 0fps static Android encoder, demand-driven animations that pause when idle or minimized.
- **Automatic Rotation**: Detects portrait ↔ landscape (`0°/90°/180°/270°`) dynamically and resizes/clamps the window within the active monitor work area.
- **Direct Input**: Left-click/drag for taps, long-press (`>450ms`), live drag, mouse wheel scrolling, plus focused keyboard/IME typing and `Ctrl+V` paste while in human control mode.
- **Shortcuts**: `Ctrl+Shift+X` toggles X-Ray `@ref` wireframes; `Ctrl+Shift+I` toggles the trace drawer.

## 6. Device, Package, Clipboard, File & Wireless ADB Commands

```bash
# Packages & processes
droiddom app list [filter]      # Third-party packages (--all or --system)
droiddom app current            # Foreground package & Activity
droiddom app info <pkg>
droiddom app stop <pkg>         # am force-stop
droiddom app clear <pkg>        # pm clear (WARNING: wipes ALL app data, logins, and local storage)
droiddom app install <app.apk>  # adb install -r -g

# Clipboard (UTF-8 via resident daemon)
droiddom clipboard get
droiddom clipboard set "Verification code: 482910"

# File transfer (refreshes MediaScanner automatically for images/video)
droiddom file push ./image.jpg
droiddom file pull /sdcard/Download/report.pdf ./
droiddom file ls /sdcard/Download

# Wireless ADB (Note: Android 11+ uses one ip:port for `wifi pair`, then a DIFFERENT main ip:port for `wifi connect`)
droiddom wifi enable
droiddom wifi pair <pairing_ip:port> <6-digit-code>
droiddom wifi connect <device_ip:port>

# Fleet & diagnostics
droiddom fleet list --json
droiddom sys notifications      # Expand notification shade (`sys collapse` to close)
droiddom sys logcat --crash -n 60
droiddom sys prop ro.product.model
```

## 7. Human Handoff & Control Gate (`handoff` / `resume`)

Use handoff on CAPTCHA, SMS/2FA, biometric login, or payment screens:

```bash
# Pause, notify human (overlay or Android notification), and optionally block until resumed:
droiddom handoff "Complete verification on phone, then click Resume" --wait --timeout 300
droiddom resume
```

- In MCP, call `android_handoff` with `wait: true` (and optional `timeout_s`, `5..=1800`) to block until the user clicks **Resume** (or query `android_control_status`).
- If neither the desktop overlay nor an Android notification can reach a human, `handoff` fails loudly instead of stalling silently.
- While human control (`user` or `handoff`) is active, ALL mutating and sensitive read operations (input, `screenshot`, `clipboard`, `app` mutations, `file` transfers, `wifi`, `statusbar`, `shell`) fail closed with `[DROID_USER_IN_CONTROL]`.
