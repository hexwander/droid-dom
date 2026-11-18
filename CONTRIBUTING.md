# Contributing

## Repository Structure

- `agent/` - On-device Java micro-agent (`app_process`, ~22 KB DEX JAR, no APK installation):
  - `CompatBridge.java` - Reflection and hidden-API compatibility across Android 10-17 (API 29-37), SurfaceFlinger screenshot capture, and Binder `IClipboard` access.
  - `TreeCollector.java` - In-memory `UiAutomation` multi-window traversal and lazy accessibility hydration for Jetpack Compose, Flutter, and Chromium WebViews.
  - `ScreenStreamer.java` - On-demand `DisplayManager.createVirtualDisplay` to hardware `MediaCodec("video/avc")` H.264 encoder.
- `src/` - Single-binary Rust host:
  - `adb.rs` & `adb_ops.rs` - Warm loopback TCP cache, privilege detection (`adb-root`, `Magisk`, `KernelSU`, `APatch`, unrooted `shell`), package manager, clipboard, file push/pull, wireless ADB, and logcat helpers.
  - `compiler.rs` - Z-order occlusion culling, IME key collapse, and compact `@ref` tree serializer.
  - `cdp.rs` - Abstract Unix socket Chrome DevTools Protocol client for WebViews and browsers.
  - `live.rs`, `overlay_win.rs`, `live_deck.html` - Frameless per-pixel alpha-transparent desktop overlay (`tao + wry`), WebCodecs H.264 decoder, WebGL perimeter shader, and Sobel-edge point-cloud renderer.
  - `mcp.rs` & `connect.rs` - stdio JSON-RPC 2.0 MCP server (newline and `Content-Length` framing) and agent configuration writer.

## Building from Source

Requires Rust (stable), JDK 17+, and the Android SDK (`platforms;android-35` or newer + `build-tools` for `d8`).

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

## Verifying Changes

With an Android device attached over ADB:

```bash
node scripts/test-mcp-e2e.mjs
```

To record framework compatibility signatures for an untested device or OS build, run `.\scripts\rom-compat-scanner.ps1` and include the resulting JSON under `compat-matrix/`.
