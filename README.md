<div align="center">

# DroidDOM

Low-latency semantic `@ref` DOM bridge, GPU-accelerated transparent 60fps H.264 desktop overlay, and MCP server for physical Android devices.

[![Release](https://img.shields.io/badge/release-v0.3.0-00f0ff?style=flat-square&labelColor=0b0f19)](https://github.com/hexwander/droid-dom/releases)
[![Android](https://img.shields.io/badge/Android-10%20--%2017%2B%20(API%2029--37)-34d399?style=flat-square&labelColor=0b0f19)](compat-matrix/COMPAT_MATRIX.md)
[![Protocol](https://img.shields.io/badge/Protocol-CLI%20%2B%20MCP%202025--03--26-a855f7?style=flat-square&labelColor=0b0f19)](SKILL.md)
[![On-Device](https://img.shields.io/badge/On--Device-Zero%20APK%20(22%20KB%20JAR)-3b82f6?style=flat-square&labelColor=0b0f19)](docs/ANDROID_16_17_INTERNALS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-f59e0b?style=flat-square&labelColor=0b0f19)](LICENSE)

[**English**](README.md) · [**简体中文**](README.zh-CN.md) · [**Usage Guide (`SKILL.md`)**](SKILL.md) · [**Framework Internals**](docs/ANDROID_16_17_INTERNALS.md) · [**Device Matrix**](compat-matrix/COMPAT_MATRIX.md)

<br/>

<img src="docs/assets/droiddom_hero_demo.gif" alt="DroidDOM live session: terminal commands paired with the transparent 60fps desktop handset overlay" width="100%" />

</div>

---

## Overview

Most mobile automation setups for LLM agents rely on `adb shell screencap` + `uiautomator dump` loops. In practice, that pipeline has three recurring problems:

1. **Latency and token overhead**: `uiautomator dump` blocks on `waitForIdle(1000, 10000)`, taking `1.8 - 3.2 s` per step (or timing out on 120 Hz animated screens) while feeding `3,500 - 9,600` tokens of raw XML or high-resolution images per turn.
2. **Missing hybrid subtrees**: Default XML dumps miss Jetpack Compose and Flutter virtual semantics (`SemanticsOwner`) as well as `WebView` link targets unless accessibility flags and hydration pulses are explicitly negotiated.
3. **Blind execution**: Running an agent against a logged-in personal phone inside a terminal offers no live visual context and no immediate way to pause execution when 2FA, CAPTCHA, or payment confirmation screens appear.

`droiddom` packages the host compiler, MCP server, ADB device toolkit, and native desktop overlay into a single `~1.5 MB` Rust executable that pushes a `22 KB` `app_process` micro-agent over token-authenticated loopback TCP—without installing an APK on the device.

<div align="center">
  <img src="docs/assets/droiddom_benchmark.svg" alt="Snapshot RTT and context token comparison" width="100%" />
</div>

| Metric / Capability | `screencap` + `uiautomator` VLM Loop | `scrcpy` Alone | **DroidDOM** |
| :--- | :--- | :--- | :--- |
| **Warm Snapshot RTT** | `1,850 - 3,200 ms` | Video mirror only | **`10.1 - 14.2 ms`** (`20x - 188x` faster) |
| **Context Size / Step** | `3,500 - 9,600 tokens` | N/A | **`~180 tokens`** (`~45` with `--diff`) |
| **Desktop Presentation** | Terminal logs only | Standard window | **Frameless GPU-accelerated transparent overlay (portrait & landscape)** |
| **Idle Power & Lifecycle** | Polling loops | Continuous stream | **0fps idle H.264 encode, demand-driven VFX, auto-teardown on MCP exit** |
| **Human Override** | Kill process / unplug cable | Manual input | **Unified `Take over` + `handoff --wait` fail-closed gate (`[DROID_USER_IN_CONTROL]`)** |
| **UI Frameworks** | Pixel OCR | Pixels only | **Native View, Compose, Flutter, Chromium/WebView (`AXTree` + `CDP`)** |

---

## Transparent Desktop Overlay (`visual` Mode)

Running `droiddom live` or `droiddom mode visual` opens a frameless, alpha-transparent native window (`tao + wry`) backed by hardware `MediaCodec` H.264 streaming (`DisplayManager` on Android 14–17+ and `SurfaceControl` fallback on Android 10–13) and GPU-accelerated `WebCodecs` (`hardwareAcceleration: "prefer-hardware"`) + GPU Canvas rendering.

Key overlay capabilities:
- **Zero Windows CMD Flash & Zero-Idle Power Savings**: Every background `adb` / host subprocess executes silently with `CREATE_NO_WINDOW` (zero flashing black console windows on Windows). On-device H.264 encoding drops to `0 fps` on static screens, WebView2 animations are strictly demand-driven and suspend when minimized/hidden, and MCP-spawned overlays tear down automatically on MCP exit.
- **Multi-Phone Management & Hot-Plug / USB→Wi-Fi Auto-Recovery**: Click the top bezel device capsule (`<Model> · <Serial>` + `USB`/`Wi-Fi` badge) to open the **Devices & Wi-Fi** tab—switch phones in-place (**Switch here**) or open independent side-by-side mirrors (**New window**). If a USB cable is unplugged, the overlay displays a live reconnecting banner, clears stale caches/forwards, and automatically resumes 60fps streaming when replugged—or seamlessly transitions to the same phone's active Wi-Fi ADB session (`ro.serialno` match).
- **Built-in Wireless ADB Manager**: One-click **USB → Wi-Fi** (`adb tcpip` + connect + optional live stream switch), direct **Connect `ip:port`**, Android 11+ **Pair (`ip:port` + 6-digit code)**, and **Disconnect** right inside the overlay drawer.
- **Screen-Off Mirroring & Automatic Rotation**: Turn off the phone's physical screen (`Alt+O`, `droiddom screen-power off`, or MCP `android_system` `screen_off`) while keeping 60fps mirroring and sub-10ms DOM control active; physical display power restores automatically on mirror close, stream disconnect, daemon exit, or `droiddom screen-power on` (or press the physical Power button). Portrait ↔ landscape (`0°/90°/180°/270°`) rotation resizes and clamps the overlay strictly inside the active monitor work area.
- **Hot-Switchable Quality Presets & Live Log Console**: Switch between `Eco (720p/30fps)`, `Balanced (1080p/60fps)`, and `HD (1440p/60fps)`—or custom max edge, bitrate, and FPS—on the fly in **Settings & Logs** without restarting the window, with persisted preferences (`Always-on-Top`, mouse shortcuts, quality) and a live scrolling device/hub event log console.
- **Full `scrcpy` Keyboard Shortcuts & Toggleable Mouse Shortcuts**: Supports primary-button click, long-press (`>450ms`), live drag, mouse wheel scrolling, focused desktop keyboard / IME typing + `Ctrl+V` paste, and persisted toggleable mouse shortcuts (default ON: **Right-click** = Back or Wake/Screen-On when display is off; **Middle-click** = Home). Any human interaction atomically pauses the agent until **Resume**.
- **Per-Serial Isolation & Local Security**: Each device binds an isolated ephemeral loopback port (`--port 0` by default) guarded by per-launch random token authentication, strict `Host`/`Origin` validation, and non-clobbering X-Ray (`snapshot_readonly`).

<details>
<summary><b>Overlay Keyboard & Mouse Shortcuts Reference (<code>Alt+/</code> Cheat Sheet)</b></summary>

| Shortcut | Action |
| :--- | :--- |
| `Alt+H` / `Alt+B` / `Alt+S` / `Alt+M` | Home / Back / Recents / Menu |
| `Alt+P` / `Alt+↑` / `Alt+↓` | Power / Volume Up / Volume Down |
| `Alt+N` / `Alt+Shift+N` | Expand / Collapse Notification Shade |
| `Alt+R` | Rotate Screen 90° clockwise |
| `Alt+O` / `Alt+Shift+O` | Screen-Off Mirroring (physical display off) / Restore Display |
| `Alt+F` / `Alt+W` | Toggle Fit-Expand / Reset Zoom (`100%`) |
| `Alt+/` (or `?` icon) | Toggle floating Shortcuts Cheat Sheet |
| `Ctrl+Shift+X` / `Ctrl+Shift+I` | Toggle X-Ray `@ref` wireframes / Inspector drawer (`Trace` · `Devices & Wi-Fi` · `Settings & Logs`) |
| **Right-click** / **Middle-click** *(toggleable, default ON)* | Back *(or Wake/Screen-On when screen is off)* / Home |

</details>

| Pointer Lock & Action VFX | `X-Ray @ref` Wireframe & `AGENT TRACE` | Human `Handoff` State |
| :---: | :---: | :---: |
| <img src="docs/assets/droiddom_live_agent_aura.png" width="280" alt="Active agent pointer and action VFX" /> | <img src="docs/assets/droiddom_live_xray_hud.png" width="380" alt="X-Ray wireframe overlay and Agent Trace timeline" /> | <img src="docs/assets/droiddom_live_handoff.png" width="280" alt="Amber handoff state" /> |
| Demand-driven GPU aura, pointer trail, and target bounds highlight | `Ctrl+Shift+X` toggles non-clobbering `@ref` wireframes; `Ctrl+Shift+I` opens the step trace | `droiddom handoff` switches to amber and fails closed on agent mutations until **Resume** |

---

## Installation

### Prebuilt Binaries

**Windows (PowerShell)**:
```powershell
irm https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.ps1 | iex
```

**macOS & Linux**:
```bash
curl -fsSL https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.sh | bash
```

Archives for Windows (`x86_64`, `aarch64`), macOS (`aarch64`, `x86_64`), and Linux (`x86_64`) are also available on the [Releases](https://github.com/hexwander/droid-dom/releases) page.

### Build from Source

Requires Rust (stable), JDK 17+, and the Android SDK (`d8` + `android.jar`):

```powershell
# Windows
.\scripts\build-agent.ps1
cargo build --release
```

```bash
# macOS / Linux
bash scripts/build-agent.sh
cargo build --release
```

Verify ADB connectivity and warm socket latency with a phone attached:

```bash
droiddom doctor
```

---

## Connecting Coding Agents (`droiddom connect`)

`droiddom` supports both CLI + `SKILL.md` invocation (zero idle context tokens) and an embedded stdio `MCP` server (compatible with both newline-delimited `2025-03-26` JSON-RPC and `Content-Length` framing).

```bash
# Check detected agent installations (verifies SKILL.md and MCP config independently)
droiddom connect status

# Configure all detected agents in visual overlay mode (preserves original config in *.droiddom.bak)
droiddom --visual connect all

# Or configure individual clients (omit --visual for explicit --headless MCP mode):
droiddom --visual connect claude-code
droiddom --visual connect codex
droiddom --visual connect cursor
droiddom --visual connect claude-desktop
```

<details>
<summary><b>Manual MCP Configuration (Claude Code, Codex, Cursor, Windsurf, Claude Desktop, Cline)</b></summary>

#### Claude Code
```bash
claude mcp add-json --scope user droiddom '{"command":"droiddom","args":["mcp","--visual"]}'
```

#### OpenAI Codex (`~/.codex/config.toml`)
```toml
[mcp_servers.droiddom]
command = "droiddom"
args = ["mcp", "--visual"]
```

#### Cursor (`~/.cursor/mcp.json`) / Windsurf / Claude Desktop / Cherry Studio / Cline
```json
{
  "mcpServers": {
    "droiddom": {
      "command": "droiddom",
      "args": ["mcp", "--visual"]
    }
  }
}
```
*(Use `["mcp", "--headless"]` for strict zero-UI headless operation.)*

</details>

### Exposed MCP Tools (20)

- **UI Perception, Input & Control**: `android_list_devices` *(reports `transport`: `usb`/`wifi`, `state`, `model`, `android_version`, `hw_serial`, SDK, ROM, warm ping)*, `android_set_mode`, `android_control_status`, `android_open`, `android_snapshot`, `android_click`, `android_type` *(supports `clear` & `submit`)*, `android_scroll` *(`down`/`up`/`left`/`right`/`forward`/`backward`)*, `android_tap` *(physical display pixels)*, `android_swipe` *(physical display pixels)*, `android_key` *(integer or named keys like `enter`/`back`/`home`)*, `android_wake`, `android_handoff` *(supports `wait: true` & `timeout_s`)*, `android_webview_eval`
- **Device & ADB Operations**: `android_screenshot` *(inline image + `physical`/`image`/`scale`/`rotation` metadata)*, `android_clipboard` *(UTF-8 get/set via resident daemon)*, `android_app` *(list, current, info, stop, `clear` [wipes all app data & logins], install, uninstall)*, `android_file` *(push with `MEDIA_SCANNER` refresh, pull, ls, rm)*, `android_wifi_adb` *(USB-to-Wi-Fi switch, pair, connect, disconnect)*, `android_system` *(Screen-Off Mirroring `screen_off`/`screen_on`, screen `rotate` `toggle|0|90|180|270|auto`, notification shade, logcat, getprop, bounded shell)*

**Snapshot & Coordinate Conventions**:
- Snapshot lines follow `@id [role:flags] "label" -> url #res (cx,cy)` and bind `@ref` IDs to a monotonic `snapshot_epoch` (returning `STALE_REF` instead of clicking the wrong element if the UI changed).
- `android_tap` and `android_swipe` always accept **physical display pixel coordinates**; divide `android_screenshot` image coordinates by the reported `scale` factor when tapping from screenshots.

---

## Execution Modes & CLI Examples

```bash
# Headless mode (0% video encoding or GPU cost)
droiddom mode headless
droiddom open calculator
droiddom snapshot --wake
droiddom click 24 --label "Digit 1"

# Visual overlay mode (spawns isolated per-device transparent 60fps desktop mirror)
droiddom mode visual
droiddom open display
droiddom snapshot
droiddom click 10 --label "Enable Dark Mode"
droiddom handoff "Verify 2FA prompt on phone, then click Resume" --wait --timeout 300
droiddom resume

# Screen-Off Mirroring & screen rotation control
droiddom screen-power off         # Turn physical screen off while mirroring/DOM stay active
droiddom screen-power on          # Restore physical display
droiddom rotate toggle            # Rotate 90° clockwise (`toggle` | `0` | `90` | `180` | `270` | `auto`)

# Common ADB & multi-device operations
droiddom devices --json           # Fast ADB device discovery (USB/Wi-Fi, state, model, Android version)
droiddom app list
droiddom app current
droiddom clipboard set "Verification code: 482910"
droiddom clipboard get
droiddom file push ./photo.jpg
droiddom wifi enable
# Android 11+ Wireless Debugging uses separate pairing and connect ports:
# droiddom wifi pair <pairing_ip:port> <6-digit-code> && droiddom wifi connect <device_ip:port>
droiddom fleet list --json
droiddom sys logcat --crash -n 60
```

---

## Browser Engines & Non-Accessible Views

When automating web pages on Android (for example `https://news.ycombinator.com` or `https://news.qq.com`), behavior depends on the underlying browser engine:

- **Standard Chromium & Android System WebView (`Chrome`, `Edge`, `Brave`, `Firefox`, `Via`, and standard in-app `android.webkit.WebView`)**: Expose a full `AccessibilityNodeProvider` virtual tree (`AXTree`) including headings, interactive controls, and `<a href>` link URLs. A single `droiddom snapshot` extracts the page's article titles and clickable `@ref` links without taking screenshots.
- **Proprietary Vendor Browser Cores (e.g. `com.heytap.browser` `McWebViewCore`, `com.vivo.browser`, UC `U4`, Quark)**: Certain pre-installed OEM browsers ship custom rendering cores that return `null` from `getAccessibilityNodeProvider()` and disable DevTools sockets in release builds. In those browsers, the accessibility tree only exposes the outer browser chrome (address bar and bottom toolbar), leaving the page body empty.

How `droiddom` handles this:
1. **Browser selection on `open`**: `droiddom open <http/https URL>` (and `android_open`) checks installed packages and explicitly launches a Chromium or System-WebView browser (`Chrome`, `Edge`, `Brave`, `Via`, `Firefox`, `Samsung Internet`) rather than letting the default OS intent fall into a stripped vendor browser.
2. **Diagnostic hint**: If a user manually opens a stripped OEM browser and `snapshot` observes zero `[virt]` or `[cdp]` web nodes, `droiddom` appends a `[Hint]` line explaining why the document body is absent.
3. **In-memory screenshot fallback**: For surfaces that genuinely have no accessibility tree—such as OpenGL/Vulkan games, HTML5 `<canvas>`, maps, image CAPTCHAs, or locked-down custom kernels—use `droiddom screenshot` (or MCP `android_screenshot`) to capture the SurfaceFlinger buffer directly in memory with explicit `physical`/`image`/`scale`/`rotation` metadata.

---

## Architecture

<div align="center">
  <img src="docs/assets/droiddom_architecture.svg" alt="DroidDOM architecture diagram" width="100%" />
</div>

See [docs/ANDROID_16_17_INTERNALS.md](docs/ANDROID_16_17_INTERNALS.md) for implementation details on `UiAutomation` connection flags, Flutter `SemanticsOwner` hydration, Z-order occlusion culling, background clipboard permissions on Android 10-17, and SELinux loopback socket transport under KernelSU / Magisk / APatch.

---

## Tested Hardware Matrix

Verified on physical Android 15, 16, and 17 hardware across unrooted `shell (uid=2000)` and rooted (`adb-root`, `Magisk`, `KernelSU`, `APatch`) setups. Full framework signature dumps are in [compat-matrix/COMPAT_MATRIX.md](compat-matrix/COMPAT_MATRIX.md).

| Device | Android / API | OS Build | Privilege | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **REDMI K90 Pro Max (`25102RKBEC`)** | Android 17 (`API 37`) | HyperOS 4.0 | `adb-root` | `12.08 ms` RTT inside 120fps Unity view (`188x` vs `uiautomator`) |
| **OnePlus 15 (`PLQ110`)** | Android 17 (`API 37`) | ColorOS / OxygenOS 17 | `KernelSU` | `10.14 ms` snapshot RTT, `0.78 ms` warm loopback ping |
| **Xiaomi 14 Pro (`23116PN5BC`)** | Android 16 (`API 36`) | HyperOS 3.0 | `adb-root` | `12.46 ms` Flutter (`SemanticsOwner`) & hybrid WebView trees |
| **OnePlus Ace 5 Ultra (`PLC110`)** | Android 16 (`API 36`) | ColorOS 16.0 | `adb-root` | First-frame WebView hydration & IME occlusion culling |
| **OnePlus Ace Pro (`PGP110`)** | Android 15 (`API 35`) | ColorOS 15.0 | `KernelSU` | 90fps H.264 desktop overlay & multi-step MCP verification |

## License

[MIT License](LICENSE)
