---
name: droiddom
description: Operate connected Android devices (API 29-37) via a sub-10ms semantic @ref DOM bridge, GPU-accelerated transparent 60fps desktop overlay, and MCP server / ADB device toolkit.
---

# DroidDOM Usage Guide

`droiddom` provides semantic `@ref` UI inspection, low-latency input injection, a per-device isolated transparent 60fps desktop mirror (portrait and landscape), and an ADB device toolkit over both CLI and MCP stdio.

## 1. Execution Modes (`visual` vs `headless`) & Multi-Device Isolation

Each attached phone gets its own isolated ephemeral overlay port (`--port 0` by default) and per-launch token authentication. Background ADB execution sets `CREATE_NO_WINDOW` on Windows (zero flashing CMD windows).

```bash
droiddom devices --json           # Fast ADB discovery (USB/Wi-Fi transport, state, model, Android version, hw_serial)
droiddom mode visual              # Opens transparent GPU-accelerated 60fps desktop overlay
droiddom mode status              # Shows mode, overlay URL, control gate state, and warm ping
droiddom mode headless            # Closes overlay (0% video/GPU cost); keeps <15ms DOM bridge hot
```

- Pass `-s <serial>` before the subcommand (or set `DROIDDOM_SERIAL`) when more than one device is online.
- In `visual` mode, manage multiple phones directly from the overlay's **Devices & Wi-Fi** tab (**Switch here** in-place or **New window** for side-by-side multi-phone control). USB hot-plug and **USB → Wi-Fi** transitions auto-recover seamlessly by matching hardware serial (`ro.serialno`).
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
# Display power (Screen-Off Mirroring) & orientation control
droiddom screen-power off       # Turn physical phone display off while keeping mirror/DOM active (auto-restored on stop/quit)
droiddom screen-power on        # Restore physical display & wake if needed
droiddom rotate toggle          # Rotate 90° clockwise (`toggle` | `0` | `90` | `180` | `270` | `auto`)
```

### MCP Tools Quick Reference (20 Tools)
- **Perception & Control**: `android_list_devices` *(includes `transport`: `"usb"`/`"wifi"`, `state`, `model`, `android_version`, `hw_serial`)*, `android_set_mode`, `android_control_status`, `android_open`, `android_snapshot`, `android_screenshot`, `android_click`, `android_type` (`clear`, `submit`), `android_scroll` (`down`/`up`/`left`/`right`/`forward`/`backward`), `android_tap`, `android_swipe`, `android_key` (named or integer), `android_wake`, `android_handoff` (`wait`, `timeout_s`), `android_webview_eval`.
- **Device & ADB**: `android_clipboard`, `android_app` (`clear` wipes ALL app data & logins), `android_file`, `android_wifi_adb`, `android_system` (`notifications`, `quick-settings`, `collapse`, `screen_off`, `screen_on`, `rotate`, `logcat`, `prop`, `shell`).

## 5. Desktop Overlay Controls (`visual` Mode)

- **GPU & Zero-Idle Power**: Hardware WebCodecs (`prefer-hardware`) + GPU Canvas presentation, 0fps static Android encoder, demand-driven animations that pause when idle or minimized, and zero Windows CMD flashes during background ADB polling.
- **Multi-Phone, Hot-Plug & Wireless ADB Hub**: Click the top bezel device capsule (`<Model> · <Serial>` + `USB`/`Wi-Fi` badge) to open the **Devices & Wi-Fi** tab: switch active device in-place, launch side-by-side **New window** mirrors, run one-click **USB → Wi-Fi** (optionally switching stream live), connect `ip:port`, pair Android 11+ devices, or disconnect Wi-Fi. Unplugged USB cables automatically reconnect on replug or switch to an active Wi-Fi session of the same phone.
- **Hot-Switchable Quality & Live Logs**: Switch stream presets live in **Settings & Logs** (`Eco 720p/30fps`, `Balanced 1080p/60fps`, `HD 1440p/60fps`, or custom max edge / bitrate / fps) with zero window restart, persist preferences (`Always-on-Top`, mouse shortcuts, quality), and inspect the live device/hub event log console.
- **Automatic Rotation & Screen-Off Mirroring**: Detects portrait ↔ landscape (`0°/90°/180°/270°`) dynamically and clamps the window within the active monitor work area. Screen-Off Mirroring (`Alt+O`) turns off the physical display while streaming continues and automatically restores the display on overlay/daemon exit.
- **Direct Input & Toggleable Mouse Shortcuts**: Left-click/drag for taps, long-press (`>450ms`), live drag, mouse wheel scrolling, plus focused keyboard/IME typing and `Ctrl+V` paste. Mouse shortcuts (default ON, toggleable in Settings): **Right-click** = Back (or Wake/Screen-On when physical screen is off), **Middle-click** = Home.
- **Keyboard Shortcuts (scrcpy-compatible, IME-safe)**:
  - `Alt+H` Home · `Alt+B` Back · `Alt+S` Recents · `Alt+M` Menu · `Alt+P` Power · `Alt+↑` / `Alt+↓` Volume Up/Down
  - `Alt+N` / `Alt+Shift+N` Expand / Collapse Notifications · `Alt+R` Rotate 90° · `Alt+O` / `Alt+Shift+O` Screen Off / Screen On
  - `Alt+F` Fit-Expand · `Alt+W` Reset Zoom (`100%`) · `Alt+/` (or `?` icon) Shortcuts Cheat Sheet
  - `Ctrl+Shift+X` Toggle X-Ray `@ref` wireframes · `Ctrl+Shift+I` Toggle Inspector drawer (`Trace` / `Devices & Wi-Fi` / `Settings & Logs`)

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
droiddom devices --json         # Fast ADB list with USB/Wi-Fi transport, state, model, Android version
droiddom fleet list --json      # Full parallel readiness check enriched with transport & state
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

- In MCP, call `android_handoff` with `wait: true` (and optional `timeout_s`, `5..=300`, default `45`) to block until the user clicks **Resume** (or query `android_control_status`).
- If neither the desktop overlay nor an Android notification can reach a human, `handoff` fails loudly instead of stalling silently.
- While human control (`user` or `handoff`) is active, ALL mutating and sensitive read operations (input, `screenshot`, `clipboard`, `screen-power`, `rotate`, `app` mutations, `file` transfers, `wifi`, `statusbar`, `shell`) fail closed with `[DROID_USER_IN_CONTROL]`.
