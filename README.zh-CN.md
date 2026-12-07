<div align="center">

# DroidDOM

面向 Android 真机的毫秒级语义 `@ref` DOM 桥接器、GPU 加速逐像素透明 60fps H.264 桌面悬浮窗与 MCP 服务端。

[![Release](https://img.shields.io/badge/release-v0.3.0-00f0ff?style=flat-square&labelColor=0b0f19)](https://github.com/hexwander/droid-dom/releases)
[![Android](https://img.shields.io/badge/Android-10%20--%2017%2B%20(API%2029--37)-34d399?style=flat-square&labelColor=0b0f19)](compat-matrix/COMPAT_MATRIX.md)
[![Protocol](https://img.shields.io/badge/Protocol-CLI%20%2B%20MCP%202025--03--26-a855f7?style=flat-square&labelColor=0b0f19)](SKILL.md)
[![On-Device](https://img.shields.io/badge/On--Device-Zero%20APK%20(22%20KB%20JAR)-3b82f6?style=flat-square&labelColor=0b0f19)](docs/ANDROID_16_17_INTERNALS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-f59e0b?style=flat-square&labelColor=0b0f19)](LICENSE)

[**English**](README.md) · [**简体中文**](README.zh-CN.md) · [**使用指南 (`SKILL.md`)**](SKILL.md) · [**系统底层细节**](docs/ANDROID_16_17_INTERNALS.md) · [**真机兼容矩阵**](compat-matrix/COMPAT_MATRIX.md)

<br/>

<img src="docs/assets/droiddom_hero_demo.gif" alt="DroidDOM 实机演示：终端指令与 60fps 透明桌面悬浮窗同步联动" width="100%" />

</div>

---

## 项目简介

现有的移动端 Agent 自动化方案大多基于 `adb shell screencap` + `uiautomator dump` 循环，在实际使用中存在三个明显瓶颈：

1. **延迟高、上下文开销大**：`uiautomator dump` 强依赖 `waitForIdle(1000, 10000)`，单步耗时普遍在 `1.8 - 3.2 s`（遇到 120 Hz 动效或游戏画面直接 10 秒超时），且每轮需向模型输入 `3,500 - 9,600` Token 的原始 XML 或高分辨率截图。
2. **混合渲染视图缺失**：默认 XML 无法完整提取 Jetpack Compose、Flutter（`SemanticsOwner`）的虚拟语义节点，也拿不到 `WebView` 内部的超链接目标地址。
3. **终端盲操缺乏可控性**：让模型在后台盲操已登录个人账号的真机时缺乏实时画面反馈，遇到二次验证（2FA）、验证码或支付确认页面时无法立即中断并交由人工处理。

`droiddom` 将宿主端语义编译器、MCP 服务端、常用 ADB 工具集与原生桌面悬浮窗打包为单个 `~1.5 MB` 的 Rust 可执行文件，手机端仅通过 `app_process` 运行一个 `22 KB` 的内存常驻微内核（通过随机 Token 鉴权的本地回环 TCP 通信，无需安装 APK，不修改 `ro.debuggable`）。

<div align="center">
  <img src="docs/assets/droiddom_benchmark.svg" alt="快照延迟与上下文开销对比" width="100%" />
</div>

| 指标 / 能力 | 传统截图 + `uiautomator` 方案 | 仅使用 `scrcpy` | **DroidDOM** |
| :--- | :--- | :--- | :--- |
| **热连接快照延迟** | `1,850 - 3,200 ms` | 仅视频画面 | **`10.1 - 14.2 ms`**（快 `20x - 188x`） |
| **单步上下文体积** | `3,500 - 9,600 tokens` | 不适用 | **`~180 tokens`**（`--diff` 约 `~45`） |
| **桌面端呈现形态** | 纯终端文本日志 | 普通矩形窗口 | **无边框 GPU 加速透明悬浮窗（自动横竖屏自适应）** |
| **空载功耗与生命周期** | 轮询常驻 | 持续编码流 | **静态画面 0fps 编码、按需动效、MCP 退出自动回收窗口** |
| **人工接管控制** | 强杀进程或拔线 | 纯手动点击 | **统一 `Take over` 与 `handoff --wait` 故障安全闸门** |
| **支持 UI 框架** | 像素 OCR 识别 | 仅像素流 | **Native、Compose、Flutter、Chromium/WebView (`AXTree` + `CDP`)** |

---

## 透明桌面悬浮窗（`visual` 模式）

执行 `droiddom live` 或 `droiddom mode visual` 会基于 `tao + wry` 启动无边框、逐像素 Alpha 透明的原生桌面窗口，并通过硬件 `MediaCodec`（Android 14–17+ 使用 `DisplayManager`，Android 10–13 自动回退 `SurfaceControl`）推送 60fps H.264 画面，由桌面端 GPU 加速的 `WebCodecs`（`prefer-hardware`）与 GPU Canvas 直接渲染。

核心体验升级：
- **Windows 零 CMD 黑框闪烁与零空载功耗**：所有后台 `adb` 与宿主子进程在 Windows 上统一设置 `CREATE_NO_WINDOW`，彻底消除黑框闪烁。画面静止时设备端 H.264 编码自动降至 `0 fps`，桌面端动画严格按需触发并在窗口最小化/隐藏时挂起；MCP 会话拉起的悬浮窗在断开时自动回收。
- **多手机管理与 USB 热插拔 / USB→Wi-Fi 自动无感恢复**：点击顶部边框设备胶囊（显示 `<机型> · <序列号>` 与 `USB`/`Wi-Fi` 标识）即可打开 **Devices & Wi-Fi** 面板，支持单窗内一键切换设备（**Switch here**）或开启独立多窗口并行操控多台手机（**New window**）。拔掉数据线时自动弹出重连横幅并清理失效转发缓存，重新插线或同机已开启无线 ADB（按硬件序列号 `ro.serialno` 自动匹配）时立即自动恢复 60fps 画面流。
- **内置无线 ADB 管理器**：悬浮窗内直接集成一键 **USB → Wi-Fi**（开启 `tcpip`、无线连接并可选无感切换当前画面流）、直连 `ip:port`、Android 11+ 无线调试配对（`ip:port` + 6 位配对码）与断开连接。
- **息屏投屏（Screen-Off Mirroring）与横竖屏自适应**：支持息屏投屏（`Alt+O`、`droiddom screen-power off` 或 MCP `android_system` `screen_off`），关闭手机物理屏幕的同时保持 60fps 投屏与毫秒级 DOM 操控；在关闭悬浮窗、视频流断开、守护进程退出或执行 `droiddom screen-power on`（或按下手机电源键）时自动恢复物理亮屏。实时监听 `0°/90°/180°/270°` 旋转并自动按当前显示器工作区缩放限位。
- **流画质热切换预设与实时日志控制台**：在 **Settings & Logs** 面板中无需重启窗口即可热切换 `Eco (720p/30fps)`、`Balanced (1080p/60fps)`、`HD (1440p/60fps)` 预设或自定义最大边长 / 码率 / 帧率，自动持久化窗口置顶、鼠标快捷键与画质偏好，并提供实时设备/热插拔/编码器事件日志控制台。
- **完整 `scrcpy` 键盘快捷键与可开关鼠标快捷键**：支持左键点击、长按（`>450ms`）、实时拖拽、滚轮滚动、中文输入法（IME）输入与 `Ctrl+V` 粘贴，以及可持久化开关的鼠标快捷键（默认开启：**右键** = 返回，息屏状态下自动唤醒亮屏；**中键** = 回到主屏 Home）。任何人工操作都会统一进入接管状态并暂停 Agent，点击 **Resume** 后恢复。
- **多设备端口隔离与本地鉴权**：每台设备默认绑定独立临时端口（`--port 0`），开启随机 Token + `Host`/`Origin` 校验，X-Ray 线框采用只读快照（`snapshot_readonly`）绝不污染 Agent 的 `@ref` 缓存。

<details>
<summary><b>悬浮窗键鼠快捷键一览（按 <code>Alt+/</code> 查看浮层速查表）</b></summary>

| 快捷键 | 功能 |
| :--- | :--- |
| `Alt+H` / `Alt+B` / `Alt+S` / `Alt+M` | 主屏 Home / 返回 Back / 多任务 Recents / 菜单 Menu |
| `Alt+P` / `Alt+↑` / `Alt+↓` | 电源键 / 音量加 / 音量减 |
| `Alt+N` / `Alt+Shift+N` | 展开 / 收起通知栏 |
| `Alt+R` | 顺时针旋转屏幕 90° |
| `Alt+O` / `Alt+Shift+O` | 息屏投屏（关闭物理屏幕） / 恢复物理亮屏 |
| `Alt+F` / `Alt+W` | 切换显示器自适应放大 / 重置 100% 缩放 |
| `Alt+/`（或侧边栏 `?` 按钮） | 开关快捷键速查表浮层 |
| `Ctrl+Shift+X` / `Ctrl+Shift+I` | 切换只读 X-Ray `@ref` 线框 / 侧边检查面板（`Trace` · `Devices & Wi-Fi` · `Settings & Logs`） |
| **鼠标右键** / **鼠标中键** *(设置中可开关，默认开启)* | 返回 Back *(息屏时自动唤醒亮屏)* / 主屏 Home |

</details>

| 指针轨迹与按需动效 | `X-Ray @ref` 线框与操作回放 | 人工接管状态 (`handoff`) |
| :---: | :---: | :---: |
| <img src="docs/assets/droiddom_live_agent_aura.png" width="280" alt="指针轨迹与动效" /> | <img src="docs/assets/droiddom_live_xray_hud.png" width="380" alt="X-Ray 线框与操作历史" /> | <img src="docs/assets/droiddom_live_handoff.png" width="280" alt="人工接管状态" /> |
| 仅在 Agent 执行动作时触发 GPU 光晕、指针轨迹与目标框高亮 | 按 `Ctrl+Shift+X` 切换只读 `@ref` 线框；按 `Ctrl+Shift+I` 展开单步耗时历史轴 | 调用 `droiddom handoff` 切换为琥珀色并阻断所有敏感/写操作，点 **Resume** 恢复 |

---

## 安装与构建

### 一键安装预编译版本

**Windows (PowerShell)**：
```powershell
irm https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.ps1 | iex
```

**macOS & Linux**：
```bash
curl -fsSL https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.sh | bash
```

也可直接前往 [Releases](https://github.com/hexwander/droid-dom/releases) 下载各平台压缩包，或从源码构建（需 Rust、JDK 17+ 与 Android SDK `d8`）：

```powershell
.\scripts\build-agent.ps1
cargo build --release
```

连接手机后检查环境与热连接延迟：

```bash
droiddom doctor
```

---

## 接入各类 Agent 客户端（`droiddom connect`）

`droiddom` 同时支持零常驻上下文开销的 **CLI + `SKILL.md`** 调用模式，以及内建的 **stdio `MCP` 服务端**（自动兼容 `2025-03-26` 换行帧与 `Content-Length` 帧）。

```bash
# 查看本机已检测到的客户端接入状态（分别校验 SKILL.md 与 MCP 配置）
droiddom connect status

# 将已检测到的客户端统一配置为可视化模式（首次修改前保留原始备份 *.droiddom.bak）
droiddom --visual connect all

# 或按需配置单个客户端（去掉 --visual 即显式写入 --headless 无头模式）：
droiddom --visual connect claude-code
droiddom --visual connect codex
droiddom --visual connect cursor
droiddom --visual connect claude-desktop
```

<details>
<summary><b>手动配置示例（Claude Code、Codex、Cursor、Windsurf、Claude Desktop、Cherry Studio、Cline）</b></summary>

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

#### Cursor / Windsurf / Claude Desktop / Cherry Studio / Cline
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
*（纯无头模式请使用 `["mcp", "--headless"]`。）*

</details>

### 内置 20 个 MCP 工具

- **界面感知、交互与人工接管**：`android_list_devices` *(返回 `transport` (`usb`/`wifi`)、`state`、机型、`android_version`、`hw_serial`、SDK、ROM 与热连接延迟)*、`android_set_mode`、`android_control_status`、`android_open`、`android_snapshot`、`android_click`、`android_type` *(支持 `clear` 清空与 `submit` 回车提交)*、`android_scroll` *(支持 `down`/`up`/`left`/`right`/`forward`/`backward`)*、`android_tap` *(物理像素坐标)*、`android_swipe` *(物理像素坐标)*、`android_key` *(支持整数键码或 `enter`/`back`/`home` 等键名)*、`android_wake`、`android_handoff` *(支持 `wait: true` 与 `timeout_s` 阻塞等待恢复)*、`android_webview_eval`
- **设备与常用 ADB 能力**：`android_screenshot` *(内存抓图，返回多模态图像及 `physical`/`image`/`scale`/`rotation` 坐标元数据)*、`android_clipboard` *(常驻守护进程 UTF-8 剪贴板读写)*、`android_app` *(安装包列表、当前前台、版本信息、强行停止、清除应用全部数据（含登录态与本地数据）、安装/卸载)*、`android_file` *(文件推拉并自动刷新系统媒体库)*、`android_wifi_adb` *(无线调试切换、配对、连接与断开)*、`android_system` *(息屏投屏 `screen_off`/`screen_on`、屏幕旋转 `rotate` `toggle|0|90|180|270|auto`、通知栏控制、Logcat 崩溃日志、系统属性、限时 Shell)*

**快照语法与坐标约定**：
- 快照节点格式为 `@id [role:flags] "label" -> url #res (cx,cy)`，并与单调递增的 `snapshot_epoch` 绑定；若界面已变化将返回 `STALE_REF` 提示重新抓取快照，避免误点错误元素。
- `android_tap` 与 `android_swipe` 始终接收**物理屏幕像素坐标**；依据 `android_screenshot` 图像点击时，请将图像坐标除以返回的 `scale` 缩放比例。
- Android 11+ 无线调试的**配对端口**与**连接端口**不同：先用配对弹窗中的 `ip:port` + 6 位配对码执行 `wifi pair`，再用无线调试主界面的 `ip:port` 执行 `wifi connect`。

---

## 运行模式与 CLI 示例

```bash
# 无头模式（0% 视频编码与 GPU 开销）
droiddom mode headless
droiddom open calculator
droiddom snapshot --wake
droiddom click 24 --label "数字 1"

# 可视化悬浮模式（为每台设备启动独立端口的 60fps 透明桌面悬浮窗）
droiddom mode visual
droiddom open display
droiddom snapshot
droiddom click 10 --label "开启深色模式"
droiddom handoff "请在手机上完成二次验证，完成后点击 Resume" --wait --timeout 300
droiddom resume

# 息屏投屏与屏幕旋转控制
droiddom screen-power off         # 关闭手机物理屏幕（保持 60fps 投屏与 DOM 操控）
droiddom screen-power on          # 恢复手机物理亮屏
droiddom rotate toggle            # 顺时针旋转 90°（支持 toggle | 0 | 90 | 180 | 270 | auto）

# 常用 ADB 与多设备能力
droiddom devices --json           # 快速列出所有 ADB 设备（含 USB/Wi-Fi、在线状态、机型、Android 版本）
droiddom app list
droiddom app current
droiddom clipboard set "Verification code: 482910"
droiddom clipboard get
droiddom file push ./photo.jpg
droiddom wifi enable
# Android 11+ 无线调试的配对端口与连接端口不同：
# droiddom wifi pair <pairing_ip:port> <6-digit-code> && droiddom wifi connect <device_ip:port>
droiddom fleet list --json
droiddom sys logcat --crash -n 60
```

---

## 浏览器内核差异与无 DOM 视图说明

在 Android 上读取网页内容（如 `https://news.ycombinator.com` 或 `https://news.qq.com`）时，能否直接从无障碍树提取网页正文取决于浏览器所使用的渲染内核：

- **标准 Chromium 与系统 WebView 浏览器（`Chrome`、`Edge`、`Brave`、`Firefox`、`Via` 及标准应用内 `android.webkit.WebView`）**：完整实现了 `AccessibilityNodeProvider` 虚拟语义树（`AXTree`），单次 `droiddom snapshot` 即可直接输出网页标题、正文条目与 `<a href>` 跳转链接，无需截图。
- **部分厂商预装的定制内核浏览器（如 `com.heytap.browser` 的 `McWebViewCore`、`com.vivo.browser`、UC `U4`、夸克等）**：部分定制浏览器在发行版中裁剪了 `getAccessibilityNodeProvider()` 实现且默认关闭 DevTools 端口，此时无障碍树仅暴露浏览器外壳（地址栏与底部工具栏 `@ref`），网页正文容器为空节点。

`droiddom` 对此做了三层处理：
1. **`open` 自动优选浏览器**：执行 `droiddom open <http/https URL>`（或 `android_open`）时，会自动检索并优先使用已安装的 Chromium 或系统 WebView 浏览器打开链接，避免被系统默认 Intent 劫持到裁剪过无障碍接口的定制浏览器中。
2. **缺失正文自动提示**：如果用户手动打开了上述定制内核浏览器且页面内没有任何 `[virt]` / `[cdp]` 网页节点，`snapshot` 会自动附加一行 `[Hint]` 说明原因。
3. **内存级截图兜底**：对于本身不存在语义树节点的场景（OpenGL/Vulkan 游戏、HTML5 `<canvas>`、地图、图形验证码或封闭内核页面），直接调用 `droiddom screenshot`（或 MCP `android_screenshot`）通过 `UiAutomation.takeScreenshot()` 在内存中抓取当前画面并返回精确的物理/图像分辨率与缩放元数据供多模态模型读取。

---

## 系统架构

<div align="center">
  <img src="docs/assets/droiddom_architecture.svg" alt="DroidDOM 架构图" width="100%" />
</div>

关于 `UiAutomation` 连接标志位、Flutter `SemanticsOwner` 懒加载唤醒、Z-order 遮挡剔除、Android 10-17 后台剪贴板权限机制以及 SELinux 本地回环通信的更多细节，请参阅 [docs/ANDROID_16_17_INTERNALS.md](docs/ANDROID_16_17_INTERNALS.md)。

---

## 真机实测矩阵

已在 Android 15、16、17 物理真机（涵盖未 Root `shell`、`adb-root`、`Magisk`、`KernelSU`、`APatch` 环境）完成验证，完整系统框架签名记录见 [compat-matrix/COMPAT_MATRIX.md](compat-matrix/COMPAT_MATRIX.md)。

| 设备型号 | Android / API | 系统版本 | 权限模式 | 实测记录 |
| :--- | :--- | :--- | :--- | :--- |
| **REDMI K90 Pro Max (`25102RKBEC`)** | Android 17 (`API 37`) | HyperOS 4.0 | `adb-root` | 120fps Unity 场景快照 `12.08 ms`（较 `uiautomator` 快 `188x`） |
| **OnePlus 15 (`PLQ110`)** | Android 17 (`API 37`) | ColorOS / OxygenOS 17 | `KernelSU` | 快照 `10.14 ms`，热连接回环 Ping `0.78 ms` |
| **Xiaomi 14 Pro (`23116PN5BC`)** | Android 16 (`API 36`) | HyperOS 3.0 | `adb-root` | Flutter (`SemanticsOwner`) `12.46 ms` 及混合 WebView 提取 |
| **OnePlus Ace 5 Ultra (`PLC110`)** | Android 16 (`API 36`) | ColorOS 16.0 | `adb-root` | 首帧 WebView 唤醒与输入法软键盘遮挡剔除 |
| **OnePlus Ace Pro (`PGP110`)** | Android 15 (`API 35`) | ColorOS 15.0 | `KernelSU` | 90fps H.264 桌面透明悬浮窗与 20 工具 MCP 验证 |

## 许可证

[MIT License](LICENSE)
