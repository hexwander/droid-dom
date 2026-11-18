# Android 10-17 Internals & Hybrid Engine Notes

Notes from inspecting `/system/framework/framework.jar` and `/system/framework/uiautomator.jar` across Android 15 (API 35), Android 16 (API 36), and Android 17 (API 37) builds.

## 1. Why `uiautomator dump` Stalls on Modern Android

1. **Unconditional `waitForIdle(1000L, 10000L)` (`DumpCommand.java:57`)**:
   - `/system/framework/uiautomator.jar` still calls `uiAutomation.waitForIdle(1000L, 10000L)` before reading the window tree. Static screens pay a 1-second floor; screens with active animations, video playback, or 120 Hz game loops hit the 10-second `TimeoutException`.
   - `getRootInActiveWindow()` returns `null` (0-byte XML) whenever `SystemUI` (`Window [SYS]`) or a floating overlay temporarily holds focus.
2. **Coexistence with Installed Accessibility Services (`UiAutomation.java:68`)**:
   - Connecting with `FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES = 1` keeps existing user accessibility services (screen readers, password managers) alive instead of unbinding them.
   - Leaving `FLAG_NOT_ACCESSIBILITY_TOOL` unset causes `UiAutomationConnection.java:607` to set `info.setAccessibilityTool(true)`, preserving visibility of Android 14-17 `BOOLEAN_PROPERTY_ACCESSIBILITY_DATA_SENSITIVE` nodes.
3. **API 35-37 & Jetpack Compose Fields (`AccessibilityNodeInfo.java`)**:
   - Standard XML dumpers drop newer node properties that `CompatBridge` reads via reflection:
     - `getStateDescription()` and `getSupplementalDescription()` (API 30 / API 36)
     - `int getChecked()` (`0=FALSE`, `1=TRUE`, `2=PARTIAL` tri-state in API 36)
     - `int getExpandedState()` (`1=COLLAPSED`, `2=PARTIAL`, `3=FULL` in API 36)
     - `isFieldRequired()` (`BOOLEAN_PROPERTY_FIELD_REQUIRED`)
     - `getUniqueId()` (Jetpack Compose `testTag` and view resource IDs)
     - High 32 bits of `mSourceNodeId` (`virtualDescendantId != -1`), used to distinguish Jetpack Compose, Flutter, and Chromium virtual nodes from standard `android.view.View` instances.

## 2. WebView & Browser DOM Extraction

### Channel A: Chromium `AXTree` + `Bundle mExtras`
- On Android 17, `UiAutomationConnection.java:604` initializes `info.flags = 114` (`64 | 32 | 16 | 2`), omitting bit `8` (`FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY`).
- `CompatBridge` sets `FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY (8)` with `FEEDBACK_ALL_MASK`, triggers lazy `AXTree` initialization on `WebView` containers, and reads Chromium's `Bundle mExtras`:
  - `AccessibilityNodeInfo.chromeRole` / `roleDescription` (`link`, `button`, `heading`, `textbox`)
  - `AccessibilityNodeInfo.targetUrl` (resolved `<a href>` target)
  - `AccessibilityNodeInfo.tag` and `AccessibilityNodeInfo.hint` (`placeholder`)

### Channel B: Chrome DevTools Protocol over Abstract Unix Sockets (`--cdp`)
- Scans `/proc/net/unix` for `@chrome_devtools_remote`, `@webview_devtools_remote_<pid>`, and `@xweb_devtools_remote_*`, resolving `<pid>` via `/proc/<pid>/cmdline`.
- Speaks RFC 6455 WebSocket directly from Rust (`src/cdp.rs`), mapping DOM client rects to physical display coordinates and dispatching native value-setter `input`/`change` events for React/Vue inputs.
- Does not modify `ro.debuggable` or global system properties.

### Vendor-Customized Browser Kernels (`McWebViewCore`, `U4`, `X5`)
- Standard Chromium browsers (`com.android.chrome`, `com.microsoft.emmx`, `com.brave.browser`, `org.mozilla.firefox`) and browsers backed by Android System WebView (`com.google.android.webview`, such as `mark.via`) expose their full page DOM through `AccessibilityNodeProvider`.
- By contrast, several pre-installed OEM browsers (for example `com.heytap.browser` using `McWebViewCore`, `com.vivo.browser`, and UC `U4` / Quark builds) wrap a stripped rendering core whose `View` container reports `android.widget.FrameLayout` with `0` accessibility children and disables DevTools sockets in release builds. In those browsers, `snapshot` only sees the outer address bar and bottom toolbar (`~10-18` `@ref`s), while the article body remains opaque.
- `DroidDOM` mitigates this in three ways:
  1. `droiddom open <http/https URL>` checks installed packages and explicitly launches a standard Chromium or System-WebView browser before falling back to the OS default `VIEW` handler.
  2. If a stripped OEM browser is already in the foreground with zero `[virt]`/`[cdp]` nodes, `compiler.rs` appends a `[Hint]` line explaining why the page body is absent.
  3. When inspecting surfaces that have no accessibility tree at all (locked-down custom kernels, OpenGL/Vulkan games, Canvas charts, CAPTCHAs), `droiddom screenshot` / `android_screenshot` captures the frame buffer in memory via `UiAutomation.takeScreenshot()`.

## 3. Flutter `SemanticsOwner` Hydration

- Flutter's `AccessibilityBridge` leaves Dart `SemanticsOwner` inactive until an accessibility client queries `FlutterView`, so an unprimed first snapshot returns an empty surface.
- `TreeCollector.awakenUnhydratedHybridViews` detects unprimed `FlutterView` / full-screen surfaces, sends `refresh()` + `ACTION_ACCESSIBILITY_FOCUS` / `ACTION_CLEAR_ACCESSIBILITY_FOCUS`, waits `22 ms` (1-2 VSync intervals), clears the `UiAutomation` cache, and re-reads the populated semantics tree.
- `CompatBridge.setNodeTextSmart` falls back to tap-to-focus before retrying `ACTION_SET_TEXT` when `TextInputPlugin` rejects edits on unfocused fields.

## 4. Privilege Modes, Process Freezers & Clipboard

- **Privilege Detection**: Supports `adb-root (uid=0)`, `su -c` (Magisk / KernelSU / APatch), `su 0 sh -c` (Toybox / LineageOS), and unrooted `shell (uid=2000)`.
- **Process Freezer Mitigation**: Under `uid=0`, writes `-800` to `/proc/self/oom_score_adj` so aggressive vendor freezer daemons (`hans`, `powerkeeper`, `pem`) do not suspend the resident socket server.
- **Background Clipboard Access (Android 10-17)**: `ClipboardService.clipboardAccessAllowed` denies background `getPrimaryClip` calls from `uid=0` (`root`) when unfocused, while granting background read exemptions to `com.android.shell` (`uid=2000`) once `READ_CLIPBOARD` appops is allowed. `adb_ops.rs` routes clipboard reads/writes through `uid=2000` with dynamic Binder parameter matching to handle OEM `IClipboard` signature extensions.

## 5. SELinux Loopback Transport (`127.0.0.1:27918`)

- When `adbd` runs in `u:r:adbd:s0` while the resident agent runs under `su` (`u:r:su:s0`, e.g. KernelSU 4.x), SELinux Enforcing blocks `unix_stream_socket { connectto }` on `localabstract` sockets.
- Binding `ServerSocket` to `127.0.0.1:27918` (and `:27919` for H.264) over `adb forward tcp` avoids cross-domain `unix_stream_socket` denials across both rooted and unrooted sessions.
