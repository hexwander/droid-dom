<div align="center">

# DroidDOM

Low-latency semantic `@ref` DOM bridge, per-pixel transparent 60fps H.264 desktop overlay, and MCP server for physical Android devices.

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

`droiddom` packages the host compiler, MCP server, ADB device toolkit, and native desktop overlay into a single `~1.5 MB` Rust executable that pushes a `22 KB` `app_process` micro-agent over loopback TCP—without installing an APK on the device.

<div align="center">
  <img src="docs/assets/droiddom_benchmark.svg" alt="Snapshot RTT and context token comparison" width="100%" />
</div>

| Metric / Capability | `screencap` + `uiautomator` VLM Loop | `scrcpy` Alone | **DroidDOM** |
| :--- | :--- | :--- | :--- |
| **Warm Snapshot RTT** | `1,850 - 3,200 ms` | Video mirror only | **`10.1 - 14.2 ms`** (`20x - 188x` faster) |
| **Context Size / Step** | `3,500 - 9,600 tokens` | N/A | **`~180 tokens`** (`~45` with `--diff`) |
| **Desktop Presentation** | Terminal logs only | Standard window | **Frameless per-pixel transparent handset overlay** |
| **Operating Modes** | Single loop | GUI only | **`headless` (`0%` GPU) and `visual` (`60fps` H.264)** |
| **Human Override** | Kill process / unplug cable | Manual input | **`Take over` button & `handoff` gate (`[DROID_USER_IN_CONTROL]`)** |
| **UI Frameworks** | Pixel OCR | Pixels only | **Native View, Compose, Flutter, Chromium/WebView (`AXTree` + `CDP`)** |

---

## Transparent Desktop Overlay (`visual` Mode)

Running `droiddom live` or `droiddom mode visual` opens a frameless, alpha-transparent native window (`tao + wry`) backed by hardware `MediaCodec` H.264 streaming (`WebCodecs`). There is no browser chrome or rectangular backdrop; the handset frame, side strip, and control bar float directly over your workspace.

| Pointer Lock & Point-Cloud Sweep | `X-Ray @ref` Wireframe & `AGENT TRACE` | Human `Handoff` State |
| :---: | :---: | :---: |
| <img src="docs/assets/droiddom_live_agent_aura.png" width="280" alt="Active agent pointer and point-cloud sweep" /> | <img src="docs/assets/droiddom_live_xray_hud.png" width="380" alt="X-Ray wireframe overlay and Agent Trace timeline" /> | <img src="docs/assets/droiddom_live_handoff.png" width="280" alt="Amber handoff state" /> |
| Sobel-edge point-cloud sweep, curved pointer trail, and target bounds lock | `Tab` toggles interactive `@ref` wireframes; `I` opens the step-by-step trace timeline | `droiddom handoff` switches to amber and blocks agent input until **Resume** |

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
# Check detected agent installations on the host
droiddom connect status

# Configure all detected agents in visual overlay mode (backs up existing configs to *.droiddom.bak)
droiddom --visual connect all

# Or configure individual clients (omit --visual for headless mode):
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
*(Use `["mcp"]` or `["mcp", "--headless"]` for headless operation.)*

</details>

### Exposed MCP Tools (18)

- **UI Perception & Input**: `android_list_devices`, `android_set_mode`, `android_open`, `android_snapshot`, `android_click`, `android_type`, `android_scroll`, `android_tap`, `android_swipe`, `android_key`, `android_handoff`, `android_webview_eval`
- **Device & ADB Operations**: `android_screenshot` *(returns inline base64 image content)*, `android_clipboard` *(UTF-8 get/set)*, `android_app` *(list, current, info, stop, clear, install, uninstall)*, `android_file` *(push with `MEDIA_SCANNER` refresh, pull, ls, rm)*, `android_wifi_adb` *(USB-to-Wi-Fi switch, pair, connect)*, `android_system` *(notification shade, logcat, getprop, bounded shell)*

---

## Execution Modes & CLI Examples

```bash
# Headless mode (0% video encoding or GPU cost)
droiddom mode headless
droiddom open calculator
droiddom snapshot --wake
droiddom click 24 --label "Digit 1"

# Visual overlay mode (spawns transparent 60fps desktop mirror)
droiddom mode visual
droiddom open display
droiddom snapshot
droiddom click 10 --label "Enable Dark Mode"
droiddom handoff "Verify 2FA prompt on phone, then click Resume"
droiddom resume

# Common ADB device operations
droiddom app list
droiddom app current
droiddom clipboard set "Verification code: 482910"
droiddom clipboard get
droiddom file push ./photo.jpg
droiddom wifi enable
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
3. **In-memory screenshot fallback**: For surfaces that genuinely have no accessibility tree—such as OpenGL/Vulkan games, HTML5 `<canvas>`, maps, image CAPTCHAs, or locked-down custom kernels—use `droiddom screenshot` (or MCP `android_screenshot`) to capture the SurfaceFlinger buffer directly in memory.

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
