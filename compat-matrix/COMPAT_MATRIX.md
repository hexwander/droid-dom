# Android Framework Signature Compatibility Matrix

## Verification Scope

- **Signature-verified hardware (table below)**: 5 physical Android 15–17 (`API 35–37`) devices dumped directly via `droiddom fleet compat-report` under rooted (`adb-root` / `KernelSU`) test setups, plus end-to-end **unrooted `shell (uid=2000)`** verification (`Uid=2000`, `Gid=2000`, `CapEff=0`, SELinux Enforcing `u:r:shell:s0`) on **Redmi `25102RKBEC`** (Android 17 / HyperOS 4.0: `10.02 ms` avg / `9.30 ms` best warm RTT vs `2347.52 ms` `uiautomator`, `234.4x` faster, `95.0%` token reduction, all 10 Android 17 capability flags active).
- **API-compatible target range**: DroidDOM targets Android 10–17 (`API 29–37`) across both unrooted `shell (uid=2000)` and rooted (`adb-root`, `Magisk`, `KernelSU`, `APatch`) privilege tiers using reflection fallbacks on older APIs (`API 29–34` are API-targeted rather than represented by signature dumps below).
- **On-device agent footprint (`v0.4.0`)**: Zero-APK `~64 KB` (`65,238` bytes) resident `droiddom-agent.jar` launched via `app_process` over token-authenticated loopback TCP.
- **Host ADB verification & desktop launch**: Verify 4-tier zero-conflict ADB resolution without an attached phone via `droiddom doctor --host-only --json`, or launch the 60fps floating Live Deck via `droiddom live` (or by double-clicking single-file `droiddom.exe` on Windows).
- **Streaming framerate cap**: Desktop overlay presets cap at `60fps` (`Eco 720p/30fps`, `Balanced 1080p/60fps`, `HD 1440p/60fps`).

| Device | Android / SDK | OS Build | Looper Ctor | Connect Flags | Multi-Display | Tri-State Checked | Expanded State | Supplemental Desc | Data Sensitive | Embedded Host Win |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Redmi 25102RKBEC** | Android 17 (`API 37`) | `CP2A.260605.016` | Yes | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| **OnePlus PLQ110** | Android 17 (`API 37`) | `PLQ110_17.0.0.104(CN01)` | Yes | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| **Xiaomi 23116PN5BC** | Android 16 (`API 36`) | `BP2A.250605.031.A3` | Yes | Yes | Yes | Yes | Yes | Yes | Yes | - |
| **OnePlus PLC110** | Android 16 (`API 36`) | `PLC110_16.0.5.700(CN01)` | Yes | Yes | Yes | Yes | Yes | Yes | Yes | - |
| **OnePlus PGP110** | Android 15 (`API 35`) | `PGP110_15.0.0.700(CN01)` | Yes | Yes | Yes | - | - | - | Yes | - |
