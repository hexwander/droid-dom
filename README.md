<div align="center">

<img src="docs/assets/droiddom-banner.svg" alt="DroidDOM — Sub-10ms Android Semantic DOM · 60fps Transparent Live Deck" width="100%" />

<br/>

**Sub-10ms semantic `@ref` DOM bridge, GPU-accelerated 60fps H.264 transparent floating Live Deck, and 20-tool MCP server for physical Android 10–17 devices.**

[![Release](https://img.shields.io/badge/release-v0.4.0-00e5ff?style=flat-square&labelColor=0b0f19)](https://github.com/hexwander/droid-dom/releases)
[![Android](https://img.shields.io/badge/Android-10--17%2B%20(API%2029--37)-34d399?style=flat-square&labelColor=0b0f19)](compat-matrix/COMPAT_MATRIX.md)
[![Protocol](https://img.shields.io/badge/Protocol-CLI%20%2B%20MCP%202025--03--26-a855f7?style=flat-square&labelColor=0b0f19)](SKILL.md)
[![On-Device](https://img.shields.io/badge/On--Device-Zero%20APK%20(~64%20KB%20JAR)-3b82f6?style=flat-square&labelColor=0b0f19)](docs/ANDROID_16_17_INTERNALS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-f59e0b?style=flat-square&labelColor=0b0f19)](LICENSE)

[**English**](README.md) · [**简体中文**](README.zh-CN.md) · [**Download & Run**](#download--quick-start) · [**Usage Guide (`SKILL.md`)**](SKILL.md) · [**Framework Internals**](docs/ANDROID_16_17_INTERNALS.md) · [**Device Matrix**](compat-matrix/COMPAT_MATRIX.md)

<br/>

<img src="docs/assets/droiddom_hero_demo.gif" alt="DroidDOM live session: terminal commands paired with the transparent 60fps desktop handset overlay" width="100%" />

</div>

---

## Why DroidDOM

Most Android automation pipelines for LLM agents rely on `adb shell screencap` + `uiautomator dump` loops, hitting three structural bottlenecks:

1. **Multi-second latency & token bloat**: `uiautomator dump` blocks on `waitForIdle(1000, 10000)`, taking `1.8 - 3.2 s` per step (or hitting 10s timeouts on 120 Hz animated screens and games) while burning `3,500 - 9,600` context tokens of raw XML or high-res screenshots every turn.
2. **Invisible hybrid UI trees**: Standard XML dumps miss Jetpack Compose and Flutter virtual semantics (`SemanticsOwner`) as well as Chromium `WebView` link URLs unless accessibility flags and hydration pulses are negotiated directly in-process.
3. **Blind terminal execution**: Running an AI agent against a logged-in personal phone inside a terminal gives zero live visual feedback and no instant way to take over when 2FA, CAPTCHA, biometric, or payment prompts appear.

`droiddom` compiles the host semantic compiler, 20-tool stdio MCP server, ADB device toolkit, and native transparent desktop overlay into a single Rust binary. On the phone, it runs a resident `~64 KB` (`65,238` bytes) `app_process` micro-agent over token-authenticated loopback TCP—**zero APK installation** and **zero `ro.debuggable` modification**.

<div align="center">
  <img src="docs/assets/droiddom_benchmark.svg" alt="DroidDOM hardware snapshot RTT and context token benchmark" width="100%" />
</div>

| Metric / Capability | `screencap` + `uiautomator` VLM Loop | `scrcpy` Alone | **DroidDOM (`v0.4.0`)** |
| :--- | :--- | :--- | :--- |
| **Warm Snapshot RTT** | `1,850 - 3,200 ms` | Video mirror only | **`10.1 - 14.2 ms`** (`20x - 188x` faster) |
| **Context Size / Step** | `3,500 - 9,600 tokens` | N/A | **`~180 tokens`** (`~45` with `--diff`) |
| **Desktop Presentation** | Terminal logs only | Standard rectangular window | **Frameless GPU-accelerated 60fps transparent floating Live Deck** |
| **Idle Power & Lifecycle** | Continuous polling | Continuous encode | **0fps static-screen idle, demand-driven VFX, lazy MCP lifecycle** |
| **Human ↔ AI Control** | Kill process / unplug cable | Manual input only | **`<1ms` touch preemption, `handoff --wait`, privacy-gated takeover** |
| **UI Frameworks** | Pixel OCR | Pixels only | **Native View, Compose, Flutter, Chromium/WebView (`AXTree` + `CDP`)** |

---

## What's New in v0.4.0

- **Single-File Windows Double-Click Launch & 4-Tier ADB Resolution**: Double-click `droiddom.exe` (with embedded multi-res `X-Ray Frame Droid` PE icon) straight from Explorer—auto-detaches the console, runs every background subprocess with `CREATE_NO_WINDOW` (zero black CMD flashes), and pops a native 1-click official Google Platform-Tools download prompt if no ADB is installed. Powered by zero-conflict 4-tier ADB resolution (`DROIDDOM_ADB` → System `PATH`/SDK → Release bundled sibling `adb` → Managed `setup-adb` with HTTPS, SHA-256 & zip-slip verification) plus cold-start ADB server handshake warming.
- **60fps GPU-Accelerated Transparent Floating Live Deck (Scheme A)**: Per-pixel alpha-transparent native overlay (`tao + wry` on WebView2 / WKWebView / WebKitGTK + WebCodecs browser fallback) with symmetric floating top/bottom capsules, a uniform concentric 8px all-screen bezel, right hardware dock, and an expandable 3-tab Inspector Drawer (`Trace` · `Devices & Wi-Fi` · `Settings`).
- **Live Hardware Landscape Rotation & Android 10–17 Screen-Off Mirroring**: Dynamic `0°/90°/180°/270°` portrait ↔ landscape resizing clamped to the active monitor work area (with automatic sensor `Auto-rotate` restoration on exit), paired with physical OLED Screen-Off Mirroring (`Alt+O`) via `SurfaceControl` / `DisplayControl` and an on-device `120s` safety watchdog lease.
- **Multi-Device Manager & Seamless USB ↔ Wi-Fi Hot-Plug**: Physical phones group into unified cards by hardware serial (`hw_serial` / `ro.serialno`) for in-place switching (**Switch here**) or parallel windows (**New window**). Includes full Android 11+ wireless pairing (`Pair 37xxx → Connect 5555 → Disconnect → Switch adbd to USB-only [adb usb]`), automatic USB unplug → Wi-Fi stream failover, and zero-device startup straight into the Wi-Fi pairing panel.
- **Human ↔ AI Collaborative Control**: Sub-millisecond (`<1ms`) `abort_input` touch preemption cancels in-flight automated gestures the instant you click or touch the screen; `handoff --wait` pauses execution for 2FA/CAPTCHA/payments; MCP `android_snapshot` is privacy-gated (`[DROID_USER_IN_CONTROL]`) during human takeover so OTP/password fields cannot be scraped; and even default `--headless` MCP sessions stream live cursor & Action Trace telemetry to an open `droiddom live` window.
- **Bidirectional Clipboard & Drag-Drop / Paste Upload**: Focused `Ctrl/⌘+C/V/X/A` and `Ctrl/⌘+Shift+V` (sync without paste), Android 17 `uid=0`-safe `uid=2000` Binder clipboard routing with timestamp write confirmation, cursor-tracked CJK IME input, and drag-and-drop or `Ctrl/⌘+V` clipboard image/file upload (≤25 MiB, atomic `_1` filename deduplication, and real Android 10–17 MediaStore URI scanning).
- **Hardened Local Security**: One-time `/?boot=<nonce>` bootstrap exchange into port-scoped `HttpOnly; SameSite=Strict` cookies (`droiddom_sid_<port>`), private `0700` user state directories, cross-device `(sessionEpoch, expectedSerial)` mutation fencing, kernel-enforced `OsFileLock` device/installer locks, atomic `file rm` symlink & system-path protection, and automatic CDP password/sensitive field redaction.

---

## Download & Quick Start

### 1. Windows Direct Double-Click (Zero Terminal Required)

Download [`droiddom-windows-x86_64.zip`](https://github.com/hexwander/droid-dom/releases) (or `droiddom-windows-aarch64.zip` on ARM64 PCs) from [**GitHub Releases**](https://github.com/hexwander/droid-dom/releases):

- **Unzip & Double-Click Offline**: Extract the `.zip` folder and double-click **`droiddom.exe`**. The bundled official `adb.exe` (`AdbWinApi.dll` + `AdbWinUsbApi.dll`) sits right next to it, so the 60fps Live Deck opens immediately even on a fresh PC with no Android SDK installed (if no USB phone is plugged in yet, it opens directly into the **Devices & Wi-Fi** pairing drawer).
- **Single-File Portable `droiddom.exe`**: You can also copy `droiddom.exe` by itself anywhere (e.g. Desktop) and double-click it—if `adb.exe` is not found on your system, DroidDOM prompts once to download and verify official Google Platform-Tools (~7 MB over HTTPS) into `%LOCALAPPDATA%\droiddom\platform-tools`.
- *Windows SmartScreen note*: Prebuilt community binaries are not Authenticode-signed yet. If SmartScreen shows *"Windows protected your PC"*, click **More info → Run anyway** (or run `Unblock-File .\droiddom.exe` in PowerShell).

### 2. One-Line CLI Installers (SHA-256 Verified)

Both installers verify [`SHA256SUMS.txt`](https://github.com/hexwander/droid-dom/releases) before staging an atomic swap into `~/.droiddom/bin` alongside the bundled minimal `adb`.

**Windows (PowerShell)** *(lock-safe transactional swap; preserves `REG_EXPAND_SZ` `%VAR%` tokens in User `PATH`)*:
```powershell
irm https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.ps1 | iex
```

**macOS & Linux**:
```bash
curl -fsSL https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.sh | bash
```

### 3. Prebuilt Release Archives (Windows / macOS / Linux)

| Platform & Architecture | Release Archive | Bundled Contents & Notes |
| :--- | :--- | :--- |
| **Windows x64** | `droiddom-windows-x86_64.zip` | `droiddom.exe` + official `adb.exe`, `AdbWinApi.dll`, `AdbWinUsbApi.dll` (WebView2 Runtime built into Win 10/11) |
| **Windows ARM64** | `droiddom-windows-aarch64.zip` | Native ARM64 `droiddom.exe` + official `adb.exe` (runs cleanly via Windows ARM64 x64 emulation) |
| **macOS Apple Silicon** | `droiddom-macos-aarch64.tar.gz` | Native `droiddom` + universal `adb` (WKWebView built into macOS) |
| **macOS Intel** | `droiddom-macos-x86_64.tar.gz` | Native `droiddom` + universal `adb` |
| **Linux x64** | `droiddom-linux-x86_64.tar.gz` | Native `droiddom` + `adb` *(Linux `aarch64` builds from source below)* |

- **macOS Gatekeeper tip**: If you download and extract a `.tar.gz` via a web browser instead of `install.sh`, clear macOS quarantine attributes once before running:
  ```bash
  xattr -cr ./droiddom ./adb && chmod +x ./droiddom ./adb
  ```
- **Linux Desktop runtime**: The native transparent overlay uses `webkit2gtk-4.1` (`sudo apt install libwebkit2gtk-4.1-0`) inside an active X11 or Wayland session. When `webkit2gtk-4.1` is absent, `droiddom live` automatically falls back to a local WebCodecs-capable Chromium/Edge browser tab.

### 4. One-Command AI Agent Wiring (`droiddom connect`)

Wire `SKILL.md` and non-destructive stdio MCP entries (preserving custom `env`, timeouts, and TOML comments while saving `*.droiddom.bak` backups) across **11 supported AI coding clients**—**Claude Code**, **OpenAI Codex**, **Cursor**, **Windsurf**, **Kimi Code**, **OpenCode**, **Antigravity**, **Claude Desktop**, **Grok CLI**, **CC-Switch**, and **OpenClaw**:

```bash
# Inspect detected AI agents, SKILL.md paths, and MCP config status
droiddom connect status

# Option A: Wire all detected agents in default headless MCP mode (0% GPU/UI overhead; still streams live telemetry if you open `droiddom live`)
droiddom connect all

# Option B: Wire all detected agents in 60fps visual Live Deck mode (lazily opens overlay on first Android tool call; auto-closes on MCP exit)
droiddom --visual connect all

# Or target individual clients (`claude-code`, `codex`, `cursor`, `windsurf`, `kimi-code`, `opencode`, `antigravity`, `claude-desktop`, `grok`, `cc-switch`, `openclaw`):
droiddom --visual connect cursor
droiddom --visual connect codex
```

<details>
<summary><b>Manual MCP Configuration Snippets (Claude Code, Codex, Cursor, Windsurf, Claude Desktop)</b></summary>

#### Claude Code
```bash
# Headless MCP (default) or swap "--headless" -> "--visual" for automatic 60fps Live Deck:
claude mcp add-json --scope user droiddom '{"command":"droiddom","args":["mcp","--visual"]}'
```

#### OpenAI Codex (`~/.codex/config.toml`)
```toml
[mcp_servers.droiddom]
command = "droiddom"
args = ["mcp", "--visual"]
```

#### Cursor (`~/.cursor/mcp.json`) / Windsurf / Claude Desktop / Kimi Code / OpenCode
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
*(Use `["mcp", "--headless"]` for strict zero-window headless MCP operation.)*

</details>

---

## Transparent Floating Live Deck (`visual` Mode)

Running `droiddom live` (or double-clicking `droiddom.exe` on Windows, or enabling `droiddom mode visual`) opens a frameless, per-pixel alpha-transparent desktop handset backed by on-device hardware `MediaCodec` H.264 (`DisplayManager` on Android 14–17+ with `SurfaceControl` fallback on Android 10–13) and desktop GPU `WebCodecs` (`hardwareAcceleration: "prefer-hardware"`).

| Pointer Lock & Action VFX | `X-Ray @ref` Wireframe & `Trace` Drawer | Human `Handoff` & Takeover Gate |
| :---: | :---: | :---: |
| <img src="docs/assets/droiddom_live_agent_aura.png" width="280" alt="Active agent pointer and action VFX" /> | <img src="docs/assets/droiddom_live_xray_hud.png" width="380" alt="X-Ray wireframe overlay and Inspector Trace timeline" /> | <img src="docs/assets/droiddom_live_handoff.png" width="280" alt="Amber human handoff state" /> |
| Demand-driven GPU aura, pointer trail, and target bounds highlight (0fps idle on static screens) | `Ctrl/⌘+Shift+X` toggles non-clobbering `@ref` wireframes; `Ctrl/⌘+Shift+I` opens `Trace` / `Devices` / `Settings` | `<1ms` touch preemption or `droiddom handoff` switches to amber and fails closed (`[DROID_USER_IN_CONTROL]`) until **Resume** |

### Live Deck Keyboard & Mouse Shortcuts Reference

Press `Alt+/` (or click `?` on the right tool strip) inside Live Deck anytime to open the interactive cheat sheet. *(On macOS, UI labels render `Alt` as `⌥` and `Ctrl` as `⌘`; both `Ctrl` and `⌘` work for `Ctrl/⌘+*` shortcuts.)*

| Shortcut | Action |
| :--- | :--- |
| `Alt+O` | **Screen-Off Mirroring / Wake** smart toggle (turns physical OLED off while 60fps stream & DOM stay active) |
| `Alt+Shift+O` | **Wake Phone Screen** explicitly (restore physical display power) |
| `Alt+P` | **Power** key *(SOS-safe: key auto-repeat is blocked to prevent 5-press Android Emergency SOS)* |
| `Alt+R` | **Rotate** phone screen 90° clockwise (restores sensor `Auto-rotate` automatically on exit) |
| `Alt+F` / `Alt+W` | **Toggle Fit-Expand** zoom / **Reset Zoom (`100%`)** & fit *(native overlay window only)* |
| `Alt+N` / `Alt+Shift+N` | **Expand** / **Collapse** Android notification shade |
| `Alt+H` / `Alt+B` / `Alt+S` / `Alt+M` | **Home** / **Back** / **Recents (App Switcher)** / **Menu** |
| `Alt+↑` / `Alt+↓` | **Volume Up** / **Volume Down** *(hold-to-repeat enabled)* |
| `Ctrl/⌘+C` / `Ctrl/⌘+X` / `Ctrl/⌘+A` | **Copy** Phone → PC / **Cut** Phone → PC / **Select All** on phone *(when handset focused)* |
| `Ctrl/⌘+V` | **Paste** PC text (≤256 KiB) or **upload clipboard screenshot/image** straight to phone *(when handset focused)* |
| `Ctrl/⌘+Shift+V` | **Sync** PC text to phone clipboard **without pasting** *(when handset focused; button also in Settings)* |
| `Ctrl/⌘+Shift+I` | Toggle 3-tab **Inspector Drawer** (`Trace` · `Devices & Wi-Fi` · `Settings`) |
| `Ctrl/⌘+Shift+X` | Toggle read-only **X-Ray `@ref` DOM** wireframes (`snapshot_readonly`, never invalidates agent `@ref`s) |
| `Alt+Esc` / `Ctrl/⌘+Shift+Esc` | **Unfocus** phone keyboard/IME back to desktop window controls |
| `Alt+/` (or `?` button) | Toggle floating **Shortcuts Cheat Sheet** modal |
| **Right-Click** *(over phone screen)* | **Back** — or **Wake Screen** when the phone display is off *(toggleable in Settings, default ON)* |
| **Middle-Click** *(over phone screen)* | **Home** *(toggleable in Settings, default ON)* |
| **Left-Click / Hold (`>450ms`) / Drag / Wheel** | **Tap** / **Long-press** / **Live swipe** / **Directional scroll** |
| **Drag & Drop files/images** | Upload files (≤25 MiB) to `/sdcard/Pictures/DroidDOM/` (images + `_1` dedupe + MediaStore scan) or `/sdcard/Download/DroidDOM/` |

---

## CLI Reference & 4-Tier ADB Management

### Zero-Conflict 4-Tier ADB Resolution

To eliminate `adb server version mismatch` kills when Android Studio or an existing SDK shell is running, `droiddom` resolves `adb` in strict priority order and warms cold `adb` servers (`000chost:version` handshake) before parallel commands:

1. **`DROIDDOM_ADB` (`env`)** — Explicit binary override (fails fast with OS-specific fix/unset commands if invalid; `doctor --fix` refuses to overwrite a broken explicit override).
2. **System `PATH` & SDK (`path`, `sdk_scan`)** — Existing `adb` on `PATH`, `ANDROID_HOME` / `ANDROID_SDK_ROOT`, or standard SDK / Homebrew / Scoop / Chocolatey paths.
3. **Bundled Release Sibling (`bundled_sibling`)** — Official minimal Google Platform-Tools `adb` unpacked next to `droiddom`.
4. **Managed Auto-Download (`cached_download`)** — HTTPS-enforced install into `%LOCALAPPDATA%\droiddom\platform-tools` (Windows) or `~/.droiddom/platform-tools` (macOS/Linux), protected by `OsFileLock`, optional SHA-256 verification, and zip-slip path validation.

```bash
# Host-only ADB verification (exits 0 with machine-readable JSON even when no phone is attached)
droiddom doctor --host-only --json

# Full host ADB + attached device framework & warm loopback RTT diagnostics (or auto-install missing ADB with --fix)
droiddom doctor
droiddom doctor --fix

# Install or refresh managed Google Platform-Tools (supports custom HTTPS mirror or offline .zip + SHA-256 pin)
droiddom setup-adb
droiddom setup-adb --url "https://mirror.example.com/platform-tools-win.zip" --sha256 "<64-hex-sha256>" --force
```

### Everyday CLI Workflow

```bash
# Launch 60fps floating Live Deck in foreground, or toggle background mode for CLI scripts
droiddom live
droiddom mode visual              # Spawn detached per-device 60fps Live Deck (`mode status` / `mode headless`)

# Semantic @ref DOM observation & <10ms actions (pass `-s <serial>` or `DROIDDOM_SERIAL` for multi-phone setups)
droiddom open "https://news.ycombinator.com"
droiddom snapshot --wake          # Z-order-culled @ref DOM (`--diff` for delta, `--cdp` for WebView DevTools DOM)
droiddom click 14 --label "Open top story"
droiddom type 22 "droiddom" --clear --submit --label "Search"
droiddom scroll 6 down            # down | up | left | right | forward | backward
droiddom tap 540 1200             # Raw physical display pixels
droiddom swipe 540 1800 540 600 260
droiddom key back                 # enter | back | home | recents | del | esc | tab | space | up/down/left/right
droiddom screenshot ./screen.jpg  # In-memory SurfaceFlinger capture (~40ms) with physical/image/scale/rotation metadata

# Screen-Off Mirroring, hardware rotation & human collaborative handoff
droiddom screen-power off         # Physical OLED off while 60fps mirror & DOM stay active (`screen-power on` restores)
droiddom rotate toggle            # toggle | 0 | 90 | 180 | 270 | auto
droiddom handoff "Approve 2FA prompt on phone, then click Resume" --wait --timeout 300
droiddom resume

# Multi-device discovery, Android 11+ Wireless ADB, apps, clipboard, files & fleet diagnostics
droiddom devices --json           # Passive ADB list (USB/Wi-Fi transport, state, model, Android version, hw_serial)
droiddom wifi enable              # 1-step USB -> Wi-Fi (`adb tcpip 5555` + auto-connect)
droiddom wifi pair 192.168.1.50:37829 482910   # Android 11+ pairing port + 6-digit code
droiddom wifi connect 192.168.1.50:41567       # Android 11+ main Wireless Debugging IP:port
droiddom wifi disconnect 192.168.1.50:41567    # Detach host Wi-Fi transport (`wifi disable` runs `adb usb`)
droiddom app list                 # `app current`, `app info <pkg>`, `app stop <pkg>`, `app clear <pkg>`, `app install <apk>`
droiddom clipboard set "Code: 482910" && droiddom clipboard get
droiddom file push ./photo.png    # Auto-scans MediaStore URI on Android 10-17 (`file pull`, `file ls`, atomic `file rm`)
droiddom fleet list --json        # Parallel multi-device RTT & ROM check (`fleet stop-all`, `fleet compat-report`)
droiddom sys logcat --crash -n 60 # `sys notifications`, `sys quick-settings`, `sys collapse`, `sys prop`, `sys shell`
```

---

## MCP Server (20 Tools)

`droiddom mcp` speaks stdio JSON-RPC 2.0 (auto-detecting `2025-03-26` newline-delimited JSON and `Content-Length` framing) and exposes **20 tools**:

- **UI Perception, Input & Human Handoff (14)**:
  - `android_list_devices` *(passive `probe: false` by default—fast ADB discovery without spawning daemons, preserving all `device`/`offline`/`unauthorized` rows; pass `probe: true` for parallel daemon RTT/ROM probing; returns `{ adb: { path, source }, probed, devices: [...] }`)*
  - `android_set_mode` *(`"visual"` or `"headless"`, global or per-`serial`; refuses to close human-owned takeover windows)*
  - `android_control_status` *(inspects `agent` / `user` / `handoff` gate state)*
  - `android_open` *(URLs, Settings aliases, package names, components, or app keywords)*
  - `android_snapshot` *(per-session in-memory `@ref` & epoch isolation; preserves Screen-Off Mirroring; **privacy-gated** with `[DROID_USER_IN_CONTROL]` during human takeover/handoff)*
  - `android_click`, `android_type` *(`clear`, `submit`)*, `android_scroll` *(`down`/`up`/`left`/`right`/`forward`/`backward`)*, `android_tap` *(physical pixels)*, `android_swipe` *(physical pixels)*, `android_key` *(named or integer)*, `android_wake`, `android_handoff` *(`wait`, `timeout_s`)*, `android_webview_eval`
- **Device, Media & Wireless ADB Toolkit (6)**:
  - `android_screenshot` *(inline multimodal image + `physical`/`image`/`scale`/`rotation` metadata)*
  - `android_clipboard` *(UTF-8 get/set via resident daemon & Android 10–17 `uid=2000` Binder bridge)*
  - `android_app` *(`list`, `current`, `info`, `stop`, `clear` [wipes all app data & logins], `install`, `uninstall`)*
  - `android_file` *(`push` with MediaStore scan, `pull`, `ls`, symlink-safe `rm`)*
  - `android_wifi_adb` *(`enable`, `pair`, `connect`, `disconnect`, `disable` [`adb usb`], `ip`)*
  - `android_system` *(`screen_off`, `screen_on`, `rotate` [`toggle|0|90|180|270|auto`], `notifications`, `quick-settings`, `collapse`, `logcat`, `prop`, bounded `shell`)*

**`@ref` Epoch & Coordinate Rules**:
- Snapshot lines follow `@id [role:flags] "label" -> url #resource_id (cx,cy)` and bind every `@ref` to a monotonic `snapshot_epoch` (returning `STALE_REF` instead of mis-clicking when the UI mutates).
- `android_tap` and `android_swipe` always take **physical display pixels** (`screen=WxH`); divide `android_screenshot` image pixel coordinates by the returned `scale` factor before tapping.

---

## Architecture & Hybrid Engine Support

<div align="center">
  <img src="docs/assets/droiddom_architecture.svg" alt="DroidDOM host-to-device architecture diagram" width="100%" />
</div>

- **Hybrid UI & WebView Extraction**: Combines `UiAutomation` (`FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES` + `FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY`), 22ms Flutter `SemanticsOwner` hydration pulses, Z-order window/IME occlusion culling, Chromium `AXTree` `Bundle mExtras` (`targetUrl`, `chromeRole`), and optional abstract Unix socket CDP splicing (`--cdp`, with automatic password/sensitive value redaction).
- **OEM Browser Handling & Visual Fallback**: `open <http/https URL>` automatically prefers installed Chromium or System-WebView browsers (`Chrome`, `Edge`, `Brave`, `Via`, `Firefox`, `Samsung Internet`) over stripped OEM browser cores (`McWebViewCore`, `U4`) that return `null` accessibility providers. If a stripped browser or game/Canvas surface is active, `snapshot` appends a diagnostic `[Hint]` and `screenshot` / `android_screenshot` provides a ~40ms in-memory SurfaceFlinger fallback.
- Deep-dive notes on Android 15–17 `framework.jar` internals, `uid=2000` clipboard rules, and SELinux loopback sockets (`127.0.0.1:27918` / `:27919`): [**`docs/ANDROID_16_17_INTERNALS.md`**](docs/ANDROID_16_17_INTERNALS.md).

---

## Tested Hardware Compatibility Matrix

- **Signature-verified hardware (table below)**: 5 physical Android 15–17 (`API 35–37`) devices verified via `droiddom fleet compat-report` across both rooted (`adb-root` / `KernelSU`) and unrooted **`shell (uid=2000)`** (`CapEff=0`, SELinux Enforcing `u:r:shell:s0`) execution modes; full framework method dumps live in [**`compat-matrix/COMPAT_MATRIX.md`**](compat-matrix/COMPAT_MATRIX.md).
- **Non-root `shell (uid=2000)` OEM note**: Standard USB debugging works out of the box for DOM snapshots, screenshots, clipboard, app/file management, and wireless ADB; on stock unrooted Xiaomi HyperOS/MIUI also enable **USB debugging (Security settings)** (`persist.security.adbinput=1`), and on ColorOS/OnePlus enable **Disable permission monitoring** so `uid=2000` input injection is permitted.
- **API-compatible target range**: Targets Android 10–17 (`API 29–37`) across both unrooted `shell (uid=2000)` and rooted (`adb-root`, `Magisk`, `KernelSU`, `APatch`) privilege tiers via reflection fallbacks (`API 29–34` are API-targeted rather than represented in the signature table below).

| Device | Android / API | OS Build | Privilege | Verified Benchmark & Notes |
| :--- | :--- | :--- | :--- | :--- |
| **REDMI K90 Pro Max (`25102RKBEC`)** | Android 17 (`API 37`) | HyperOS 4.0 | **`shell (uid=2000)`** + `adb-root` | **`shell (uid=2000)` (`u:r:shell:s0`, `CapEff=0`)**: `10.02 ms` avg / `9.30 ms` best warm RTT vs `2347.52 ms` `uiautomator` (**`234.4x`** faster, **`95.0%`** fewer tokens), UTF-8 clipboard, screenshot & fleet verified; `adb-root`: `12.08 ms` RTT inside 120fps Unity view (`188x`) |
| **OnePlus 15 (`PLQ110`)** | Android 17 (`API 37`) | ColorOS / OxygenOS 17 | `KernelSU` | `10.14 ms` snapshot RTT, `0.78 ms` warm loopback ping |
| **Xiaomi 14 Pro (`23116PN5BC`)** | Android 16 (`API 36`) | HyperOS 3.0 | `adb-root` | `12.46 ms` Flutter (`SemanticsOwner`) & hybrid WebView trees |
| **OnePlus Ace 5 Ultra (`PLC110`)** | Android 16 (`API 36`) | ColorOS 16.0 | `adb-root` | First-frame WebView hydration & IME occlusion culling |
| **OnePlus Ace Pro (`PGP110`)** | Android 15 (`API 35`) | ColorOS 15.0 | `KernelSU` | 60fps H.264 transparent Live Deck & 20-tool MCP suite |

---

## Build from Source

Requires **Rust (stable)**, **JDK 17+**, and **Android SDK** (`build-tools` `d8` + `platforms` `android.jar`; on Linux also install `libgtk-3-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`):

```powershell
# Windows (compiles ~64 KB droiddom-agent.jar, embeds multi-res PE icon via build.rs, builds droiddom.exe)
.\scripts\build-agent.ps1
cargo build --release --locked
```

```bash
# macOS & Linux
bash scripts/build-agent.sh
cargo build --release --locked
```

## License

Released under the [MIT License](LICENSE).
