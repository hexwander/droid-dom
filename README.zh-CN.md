<div align="center">

# DroidDOM

面向 Android 真机的毫秒级语义 `@ref` DOM 桥接器、逐像素透明 60fps H.264 桌面悬浮窗与 MCP 服务端。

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

`droiddom` 将宿主端语义编译器、MCP 服务端、常用 ADB 工具集与原生桌面悬浮窗打包为单个 `~1.5 MB` 的 Rust 可执行文件，手机端仅通过 `app_process` 运行一个 `22 KB` 的内存常驻微内核（无需安装 APK，不修改 `ro.debuggable`）。

<div align="center">
  <img src="docs/assets/droiddom_benchmark.svg" alt="快照延迟与上下文开销对比" width="100%" />
</div>

| 指标 / 能力 | 传统截图 + `uiautomator` 方案 | 仅使用 `scrcpy` | **DroidDOM** |
| :--- | :--- | :--- | :--- |
| **热连接快照延迟** | `1,850 - 3,200 ms` | 仅视频画面 | **`10.1 - 14.2 ms`**（快 `20x - 188x`） |
| **单步上下文体积** | `3,500 - 9,600 tokens` | 不适用 | **`~180 tokens`**（`--diff` 约 `~45`） |
| **桌面端呈现形态** | 纯终端文本日志 | 普通矩形窗口 | **无边框逐像素透明手机悬浮窗** |
| **运行模式** | 单一循环 | 仅图形界面 | **`headless` 无头模式 (`0%` GPU) 与 `visual` 60fps 悬浮模式** |
| **人工接管控制** | 强杀进程或拔线 | 纯手动点击 | **`Take over` 一键接管与 `handoff` 安全闸门** |
| **支持 UI 框架** | 像素 OCR 识别 | 仅像素流 | **Native、Compose、Flutter、Chromium/WebView (`AXTree` + `CDP`)** |

---

## 透明桌面悬浮窗（`visual` 模式）

执行 `droiddom live` 或 `droiddom mode visual` 会基于 `tao + wry` 启动无边框、逐像素 Alpha 透明的原生桌面窗口，并通过硬件 `MediaCodec` 推送 60fps H.264 画面（`WebCodecs` 解码）。桌面上没有浏览器外壳或矩形背景底板，仅保留手机机身、侧边快捷栏与底部状态胶囊。

| 指针轨迹与点云扫描 | `X-Ray @ref` 线框与操作回放 | 人工接管状态 (`handoff`) |
| :---: | :---: | :---: |
| <img src="docs/assets/droiddom_live_agent_aura.png" width="280" alt="指针轨迹与边缘点云" /> | <img src="docs/assets/droiddom_live_xray_hud.png" width="380" alt="X-Ray 线框与操作历史" /> | <img src="docs/assets/droiddom_live_handoff.png" width="280" alt="人工接管状态" /> |
| 基于实时画面边缘的 3D 点云扫描、弧形指针轨迹与目标框锁定 | 按 `Tab` 切换 `@ref` 交互热区线框；按 `I` 展开单步耗时历史轴 | 调用 `droiddom handoff` 切换为琥珀色并阻断模型输入，点 **Resume** 恢复 |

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
# 查看本机已检测到的客户端接入状态
droiddom connect status

# 将已检测到的客户端统一配置为可视化模式（修改前自动备份为 *.droiddom.bak）
droiddom --visual connect all

# 或按需配置单个客户端（去掉 --visual 即为无头模式）：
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

</details>

### 内置 18 个 MCP 工具

- **界面感知与交互**：`android_list_devices`、`android_set_mode`、`android_open`、`android_snapshot`、`android_click`、`android_type`、`android_scroll`、`android_tap`、`android_swipe`、`android_key`、`android_handoff`、`android_webview_eval`
- **设备与常用 ADB 能力**：`android_screenshot` *(内存抓图并直接返回多模态图像内容)*、`android_clipboard` *(UTF-8 剪贴板读写)*、`android_app` *(安装包列表、当前前台、版本信息、强行停止、清缓存、安装/卸载)*、`android_file` *(文件推拉并自动刷新系统媒体库)*、`android_wifi_adb` *(无线调试切换与配对)*、`android_system` *(通知栏控制、Logcat 崩溃日志、系统属性、限时 Shell)*

---

## 浏览器内核差异与无 DOM 视图说明

在 Android 上读取网页内容（如 `https://news.ycombinator.com` 或 `https://news.qq.com`）时，能否直接从无障碍树提取网页正文取决于浏览器所使用的渲染内核：

- **标准 Chromium 与系统 WebView 浏览器（`Chrome`、`Edge`、`Brave`、`Firefox`、`Via` 及标准应用内 `android.webkit.WebView`）**：完整实现了 `AccessibilityNodeProvider` 虚拟语义树（`AXTree`），单次 `droiddom snapshot` 即可直接输出网页标题、正文条目与 `<a href>` 跳转链接，无需截图。
- **部分厂商预装的定制内核浏览器（如 `com.heytap.browser` 的 `McWebViewCore`、`com.vivo.browser`、UC `U4`、夸克等）**：部分定制浏览器在发行版中裁剪了 `getAccessibilityNodeProvider()` 实现且默认关闭 DevTools 端口，此时无障碍树仅暴露浏览器外壳（地址栏与底部工具栏 `@ref`），网页正文容器为空节点。

`droiddom` 对此做了三层处理：
1. **`open` 自动优选浏览器**：执行 `droiddom open <http/https URL>`（或 `android_open`）时，会自动检索并优先使用已安装的 Chromium 或系统 WebView 浏览器打开链接，避免被系统默认 Intent 劫持到裁剪过无障碍接口的定制浏览器中。
2. **缺失正文自动提示**：如果用户手动打开了上述定制内核浏览器且页面内没有任何 `[virt]` / `[cdp]` 网页节点，`snapshot` 会自动附加一行 `[Hint]` 说明原因。
3. **内存级截图兜底**：对于本身不存在语义树节点的场景（OpenGL/Vulkan 游戏、HTML5 `<canvas>`、地图、图形验证码或封闭内核页面），直接调用 `droiddom screenshot`（或 MCP `android_screenshot`）通过 `UiAutomation.takeScreenshot()` 在内存中抓取当前画面供多模态模型读取。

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
| **OnePlus Ace Pro (`PGP110`)** | Android 15 (`API 35`) | ColorOS 15.0 | `KernelSU` | 90fps H.264 桌面透明悬浮窗与 18 工具 MCP 验证 |

## 许可证

[MIT License](LICENSE)
