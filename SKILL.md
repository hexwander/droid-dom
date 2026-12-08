---
name: droiddom
description: Operate connected Android devices (API 29-37) via a sub-10ms semantic @ref DOM bridge, GPU-accelerated transparent 60fps desktop overlay, and MCP server / ADB device toolkit.
---

# DroidDOM Usage Guide

`droiddom` provides semantic `@ref` UI inspection, low-latency input injection, a per-device isolated transparent 60fps desktop mirror (portrait and landscape), and a 20-tool MCP server / ADB device toolkit backed by a zero-APK `~64 KB` (`65,238` bytes) resident `app_process` micro-agent.

## 1. Execution Modes (`visual` vs `headless`), ADB Resolution & Multi-Device Isolation

Each attached phone gets its own isolated ephemeral overlay port (`--port 0` by default), kernel-enforced `OsFileLock` single-owner per-device lock, and per-launch token authentication (`droiddom_sid_<port>` `HttpOnly; SameSite=Strict` cookie). Background ADB execution sets `CREATE_NO_WINDOW` on Windows (zero flashing CMD windows), and double-clicking single-file `droiddom.exe` in Windows Explorer auto-detaches its console to launch the 60fps Live Deck directly (prompting to download official Google Platform-Tools in 1 click if no ADB is installed).

DroidDOM resolves `adb` across a **4-tier zero-conflict fallback chain** (preferring existing system/SDK ADB so Android Studio and shell sessions never suffer `adb server version mismatch` kills):
1. `env` — `DROIDDOM_ADB` explicit override (fails fast with OS-specific unset/fix commands if invalid; `doctor --fix` will NOT silently download managed ADB over an invalid override)
2. `path` / `sdk_scan` — `PATH`, `ANDROID_HOME` / `ANDROID_SDK_ROOT`, and standard OS SDK / Homebrew / Scoop / Chocolatey paths (broken implicit candidates fall through automatically with diagnostics)
3. `bundled_sibling` — official minimal Google Platform-Tools `adb` bundled alongside `droiddom` in prebuilt Windows (`x86_64`/`aarch64`), macOS (universal `aarch64`/`x86_64`), and Linux (`x86_64`) releases
4. `cached_download` — managed Platform-Tools installed via `droiddom setup-adb` or `droiddom doctor --fix` (`%LOCALAPPDATA%\droiddom\platform-tools` on Windows, `~/.droiddom/platform-tools` on macOS/Linux; enforces HTTPS by default and supports `--url <HTTPS_OR_LOCAL_ZIP>`, `--sha256 <HEX>`, and `DROIDDOM_ADB_URL`)

```bash
droiddom doctor --host-only --json  # Verify host ADB resolution cleanly (exits 0 with no phone attached)
droiddom doctor                     # Inspect ADB resolution (path/source/version) & daemon RTT
droiddom doctor --fix               # Auto-download managed ADB if absent (not invalid override), then run diagnostics
droiddom setup-adb [--url <HTTPS_OR_LOCAL_ZIP>] [--sha256 <HEX>] [--force]  # Install or refresh managed Platform-Tools
droiddom devices --json             # Fast passive ADB discovery (USB/Wi-Fi transport, state, model, Android version, hw_serial)
droiddom mode visual                # Opens transparent GPU-accelerated 60fps desktop overlay
droiddom mode status                # Shows mode, overlay URL, control gate state, and warm ping
droiddom mode headless              # Closes overlay (0% video/GPU cost; refuses while human takeover is active); keeps <15ms DOM bridge hot
```

- Pass `-s <serial>` before the subcommand (or set `DROIDDOM_SERIAL`) when more than one device is online.
- In `visual` mode, manage multiple phones directly from the floating top device capsule (**Devices & Wi-Fi** tab: **Switch here** in-place or **New window** for side-by-side multi-phone control). USB hot-plug and **USB → Wi-Fi** transitions auto-recover seamlessly by matching hardware serial (`ro.serialno`).
- In MCP sessions, Visual Decks spawn lazily only when an Android tool is actually called (zero rogue windows for idle MCP sessions), and session-owned Visual Decks shut down automatically when MCP closes. Use `android_set_mode` (`"visual"` | `"headless"`) with optional `serial` for per-device mode overrides; switching to `headless` refuses to kill human-owned takeover windows (`[DROID_USER_IN_CONTROL]`).
- Desktop overlay runtime prerequisites: WebView2 Runtime on Windows, WKWebView on macOS, `webkit2gtk-4.1` + active X11/Wayland session on Linux (browser fallback requires a Chromium/Edge/WebCodecs-capable browser).

## 2. Snapshot Grammar, `@ref` Epoch Lifetime & Coordinate Space

### Snapshot Grammar
Each interactive or visible line in `snapshot` / `android_snapshot` uses:

```text
@id [role:flags] "label" -> url #resource_id (cx,cy)
```

The header reports `screen=WxH`, `rot=<deg>`, orientation (`portrait`/`landscape`), `epoch`, and `pkg`.

### `@ref` Lifetime Rules
- Every `@ref` is bound to a monotonic `snapshot_epoch` on the device; CLI caches per serial in a private user state directory, while each MCP server process stores per-serial `@ref` maps and observed epochs strictly in memory (preventing cross-session `@ref` substitution; overlay X-Ray uses `snapshot_readonly` and never invalidates agent `@ref`s).
- `@ref` IDs expire on the next snapshot or UI navigation. If any action returns `STALE_REF`, re-run `droiddom snapshot` (or `android_snapshot`) before retrying.
- Routine `android_snapshot` (`wake_if_needed: true` default) wakes sleeping displays while preserving explicit Screen-Off Mirroring when active.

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
- **Perception & Control**: `android_list_devices` *(passive by default: `probe: false` runs fast ADB discovery without spawning daemons and preserves all `device`/`offline`/`unauthorized` rows; pass `probe: true` for parallel daemon RTT/ROM probing; returns `{ adb: { path, source }, probed, devices: [...] }`)*, `android_set_mode`, `android_control_status`, `android_open`, `android_snapshot`, `android_screenshot`, `android_click`, `android_type` (`clear`, `submit`), `android_scroll` (`down`/`up`/`left`/`right`/`forward`/`backward`), `android_tap`, `android_swipe`, `android_key` (named or integer), `android_wake`, `android_handoff` (`wait`, `timeout_s`), `android_webview_eval`.
- **Device & ADB**: `android_clipboard`, `android_app` (`clear` wipes ALL app data & logins), `android_file`, `android_wifi_adb` (`enable`, `pair`, `connect`, `disconnect`, `disable` [runs `adb usb`], `ip`), `android_system` (`notifications`, `quick-settings`, `collapse`, `screen_off`, `screen_on`, `rotate`, `logcat`, `prop`, `shell`).

## 5. Desktop Overlay Controls (`visual` Mode)

- **Symmetric Floating Capsules & Uniform All-Screen Bezel**: Clean 3-tier centered handset stack—floating top device capsule (`<Model> · <Serial>` + `USB`/`Wi-Fi` badge), uniform slim 8px concentric all-screen bezel, and floating bottom control capsule (`Agent` / `Take over` / `Resume`)—staying aligned to the phone chassis in portrait and landscape whether the Inspector drawer is open or closed.
- **GPU, Zero-Idle Power & Resilient Streaming**: Hardware WebCodecs (`prefer-hardware`) + GPU Canvas presentation, immediate stream greeting with low-overhead idle refresh and liveness heartbeats, demand-driven animations that pause when minimized, OS-enforced single-owner per-device locks, and zero Windows CMD flashes during background ADB polling.
- **Multi-Phone, Hot-Plug & Wireless ADB Hub**: Click the floating top device capsule to open **Devices & Wi-Fi**: switch active device in-place, launch side-by-side **New window** mirrors, run one-click **USB → Wi-Fi** (optionally switching stream live), pair Android 11+ devices (`37xxx` pairing port), connect `ip:port` (`5555`/connect port), disconnect host Wi-Fi, or disable device TCP 5555 (`adb usb`). Unplugged USB cables automatically reconnect on replug or switch to an active Wi-Fi session of the same phone.
- **Bidirectional Clipboard & Drag-Drop / Screenshot Paste Upload**:
  - Handset-focused keyboard shortcuts (OS-aware `Ctrl` on Windows/Linux, `Cmd` on macOS): `Ctrl/Cmd+C` (copy from Android → PC clipboard), `Ctrl/Cmd+X` (cut → PC clipboard), `Ctrl/Cmd+A` (select all on Android), `Ctrl/Cmd+V` (paste PC text directly into Android, or paste a desktop screenshot/image straight to Android), and `Ctrl/Cmd+Shift+V` (Sync to Phone Clipboard without pasting). Quick `Copy Phone → PC` / `Sync PC → Phone` buttons are also in **Settings & Logs**.
  - Drag and drop files (up to 25 MiB each) onto the live handset screen—or paste clipboard screenshots via `Ctrl/Cmd+V`—to upload directly: images route to `/sdcard/Pictures/DroidDOM/` (with MediaStore scan status reporting), and other files route to `/sdcard/Download/DroidDOM/` with automatic name deduplication.
- **Hot-Switchable Quality & Live Logs**: Switch stream presets live in **Settings & Logs** (`Eco 720p/30fps`, `Balanced 1080p/60fps`, `HD 1440p/60fps`, or custom max edge / bitrate / fps up to `60fps`) with zero window restart, persist preferences (`Always-on-Top`, mouse shortcuts, quality), and inspect the live device/hub event log console.
- **Automatic Rotation & Screen-Off Mirroring**: Detects portrait ↔ landscape (`0°/90°/180°/270°`) dynamically and clamps the window within the active monitor work area. Screen-Off Mirroring (`Alt+O`) turns off the physical display while streaming continues (preserved across transient viewer hide under a bounded safety lease and routine snapshots) and automatically restores the display on overlay/daemon exit.
- **Direct Input & Toggleable Mouse Shortcuts**: Left-click/drag for taps, long-press (`>450ms`), live drag, mouse wheel scrolling, plus focused keyboard/IME typing. Mouse shortcuts (default ON, toggleable in Settings): **Right-click** = Back (or Wake/Screen-On when physical screen is off), **Middle-click** = Home.
- **Keyboard Shortcuts (IME-safe; `Alt+F`/`Alt+W` apply to native overlay window only)**:
  - `Ctrl/Cmd+C` / `Ctrl/Cmd+X` Copy / Cut Phone → PC · `Ctrl/Cmd+A` Select All · `Ctrl/Cmd+V` Paste Text or Screenshot Image · `Ctrl/Cmd+Shift+V` Sync to Phone Clipboard (no paste)
  - `Alt+H` Home · `Alt+B` Back · `Alt+S` Recents · `Alt+M` Menu · `Alt+P` Power *(SOS-safe, no auto-repeat)* · `Alt+↑` / `Alt+↓` Volume Up/Down
  - `Alt+N` / `Alt+Shift+N` Expand / Collapse Notifications · `Alt+R` Rotate 90° · `Alt+O` Screen-Off/Wake Toggle · `Alt+Shift+O` Explicit Wake
  - `Alt+F` Fit-Expand *(native overlay)* · `Alt+W` Reset Zoom (`100%`, *native overlay*) · `Alt+Esc` / `Ctrl/Cmd+Shift+Esc` Unfocus Phone Keyboard · `Alt+/` (or `?` icon) Shortcuts Cheat Sheet
  - `Ctrl/Cmd+Shift+X` Toggle X-Ray `@ref` wireframes · `Ctrl/Cmd+Shift+I` Toggle Inspector drawer (`Trace` / `Devices & Wi-Fi` / `Settings`)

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
droiddom wifi disconnect <device_ip:port>   # Detaches host transport only
droiddom wifi disable                       # Closes device TCP 5555 listener (`adb usb`)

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
- Touching or clicking the Live Deck triggers `<1ms` `abort_input` preemption to cancel any in-flight automated gesture immediately. While human control (`user` or `handoff`) is active, ALL mutating and sensitive read operations (MCP `android_snapshot`, input, `screenshot`, `clipboard`, `screen-power`, `rotate`, `app` mutations, `file` transfers, `wifi`, `statusbar`, `shell`, and agent-initiated `mode headless` / `android_set_mode(headless)`) fail closed with `[DROID_USER_IN_CONTROL]`.
