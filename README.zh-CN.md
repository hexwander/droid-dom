<div align="center">

<img src="docs/assets/droiddom-banner.svg" alt="DroidDOM — Sub-10ms Android Semantic DOM · 60fps Transparent Live Deck" width="100%" />

<br/>

**面向 Android 10–17 真机的 `<10ms` 语义 `@ref` DOM 桥接器、GPU 加速 60fps H.264 透明桌面悬浮舱（Live Deck）与 20 工具原生 MCP 服务端。**

[![Release](https://img.shields.io/badge/release-v0.4.0-00e5ff?style=flat-square&labelColor=0b0f19)](https://github.com/hexwander/droid-dom/releases)
[![Android](https://img.shields.io/badge/Android-10--17%2B%20(API%2029--37)-34d399?style=flat-square&labelColor=0b0f19)](compat-matrix/COMPAT_MATRIX.md)
[![Protocol](https://img.shields.io/badge/Protocol-CLI%20%2B%20MCP%202025--03--26-a855f7?style=flat-square&labelColor=0b0f19)](SKILL.md)
[![On-Device](https://img.shields.io/badge/On--Device-Zero%20APK%20(~64%20KB%20JAR)-3b82f6?style=flat-square&labelColor=0b0f19)](docs/ANDROID_16_17_INTERNALS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-f59e0b?style=flat-square&labelColor=0b0f19)](LICENSE)

[**English**](README.md) · [**简体中文**](README.zh-CN.md) · [**下载与快速开始**](#下载与快速开始) · [**使用指南 (`SKILL.md`)**](SKILL.md) · [**系统底层细节**](docs/ANDROID_16_17_INTERNALS.md) · [**真机兼容矩阵**](compat-matrix/COMPAT_MATRIX.md)

<br/>

<img src="docs/assets/droiddom_hero_demo.gif" alt="DroidDOM 实机演示：终端指令与 60fps 透明桌面悬浮窗同步联动" width="100%" />

</div>

---

## 为什么选择 DroidDOM

现有的移动端 LLM Agent 自动化方案大多基于 `adb shell screencap` + `uiautomator dump` 循环，在真实高频使用中受制于三大结构性瓶颈：

1. **秒级延迟与上下文膨胀**：`uiautomator dump` 强依赖 `waitForIdle(1000, 10000)`，单步耗时普遍在 `1.8 - 3.2 s`（遇到 120 Hz 动效或游戏画面直接触发 10 秒超时），且每轮需向模型喂入 `3,500 - 9,600` Token 的原始 XML 或高分辨率截图。
2. **混合渲染子树不可见**：标准 XML 转储无法完整提取 Jetpack Compose、Flutter（`SemanticsOwner`）的虚拟语义树，也无法直接拿到 Chromium `WebView` 内部的超链接目标地址，除非在进程内显式协商无障碍标志位并执行懒加载唤醒脉冲。
3. **终端盲操缺乏人工协同**：让模型在后台盲操已登录个人账号的真机不仅缺乏实时画面反馈，在遇到二次验证（2FA）、图形验证码、生物识别或支付确认界面时更无法瞬间中断并安全交由人工接管。

`droiddom` 将宿主端语义编译器、20 工具 stdio MCP 服务端、ADB 设备工具集与原生透明桌面悬浮窗打包为单个 Rust 可执行文件；手机端仅通过 `app_process` 运行一个常驻内存的 `~64 KB`（`65,238` 字节）微内核并通过随机 Token 鉴权的本地回环 TCP 通信——**无需安装任何 APK，也不修改 `ro.debuggable`**。

<div align="center">
  <img src="docs/assets/droiddom_benchmark.svg" alt="DroidDOM 真机快照延迟与上下文 Token 对比基准" width="100%" />
</div>

| 指标 / 能力 | 传统截图 + `uiautomator` 方案 | 仅使用 `scrcpy` | **DroidDOM (`v0.4.0`)** |
| :--- | :--- | :--- | :--- |
| **热连接快照延迟** | `1,850 - 3,200 ms` | 仅视频画面 | **`10.1 - 14.2 ms`**（快 `20x - 188x`） |
| **单步上下文体积** | `3,500 - 9,600 tokens` | 不适用 | **`~180 tokens`**（`--diff` 约 `~45`） |
| **桌面端呈现形态** | 纯终端文本日志 | 普通矩形窗口 | **无边框 GPU 加速 60fps 逐像素透明桌面悬浮舱（Live Deck）** |
| **空载功耗与生命周期** | 持续轮询常驻 | 持续视频编码 | **静态画面 0fps 编码、按需 GPU 动效、MCP 懒启动与自动回收** |
| **人机协同控制** | 强杀进程或拔线 | 纯手动输入 | **`<1ms` 触控抢占、`handoff --wait` 与接管期隐私闸门** |
| **支持 UI 框架** | 像素 OCR 识别 | 仅像素流 | **Native View、Compose、Flutter、Chromium/WebView (`AXTree` + `CDP`)** |

---

## v0.4.0 核心更新

- **Windows 单文件双击即用与零冲突 4 级 ADB 解析**：`droiddom.exe` 内嵌多尺寸 `X-Ray Frame Droid` 原生 PE 图标，在资源管理器中双击即可自动剥离控制台启动悬浮舱；所有后台子进程统一启用 `CREATE_NO_WINDOW`（彻底消除黑色 CMD 闪窗），未检测到 ADB 时自动弹出原生对话框一键下载校验官方 Google Platform-Tools。内置 4 级零冲突 ADB 解析链（`DROIDDOM_ADB` → 系统 `PATH`/SDK → 发布包同目录 `adb` → 托管 `setup-adb`［强制 HTTPS + SHA-256 + Zip-Slip 路径校验］）及冷启动 ADB 服务握手预热。
- **60fps GPU 加速透明桌面悬浮舱（Scheme A 布局）**：基于 `tao + wry`（Windows WebView2 / macOS WKWebView / Linux WebKitGTK + 现代浏览器 WebCodecs 回退）构建逐像素 Alpha 透明无边框窗口，采用上下对称悬浮胶囊、四边等宽 8px 同心全面屏边框、右侧硬件工具栏，以及可展开的三标签检查抽屉（`Trace` · `Devices & Wi-Fi` · `Settings`）。
- **真机硬件横屏旋转与 Android 10–17 息屏投屏**：支持 `0°/90°/180°/270°` 横竖屏实时重排并严格限位在当前显示器工作区内（退出时自动恢复传感器 `Auto-rotate`）；基于 `SurfaceControl` / `DisplayControl` 实现物理 OLED 息屏投屏（`Alt+O`），配合设备端 `120s` 安全看门狗租约防止异常黑屏。
- **多设备管理与 USB ↔ Wi-Fi 无感热切换**：按物理硬件序列号（`hw_serial` / `ro.serialno`）聚合多传输通道设备卡片，支持单窗就地切机（**Switch here**）与多窗口并行操控（**New window**）；完整内置 Android 11+ 无线调试流（`Pair 37xxx 配对 → Connect 5555 连接 → Disconnect 断开 → Switch adbd to USB-only [adb usb]`），拔掉 USB 自动无感切换至同机 Wi-Fi 流，无设备连接启动时直接进入无线配对面板。
- **人机无缝协同控制**：人工点击或触碰悬浮窗的瞬间触发 `<1ms` `abort_input` 抢占指令，立即中止正在执行的自动化手势；`handoff --wait` 支持在 2FA/验证码/支付界面暂停并等待人工点按 **Resume**；人工接管期间 MCP `android_snapshot` 同样受隐私闸门保护（返回 `[DROID_USER_IN_CONTROL]`，防止后台抓取验证码或密码输入框）；即便在默认 `--headless` MCP 模式下，手动打开的 `droiddom live` 也能实时接收 AI 光标轨迹与步骤回放。
- **双向剪贴板与拖拽 / 截图粘贴直传**：聚焦手机画面时支持 `Ctrl/⌘+C/V/X/A` 与 `Ctrl/⌘+Shift+V`（仅同步剪贴板不粘贴），通过 Android 17 `uid=0` 安全的 `uid=2000` Binder 桥接与时间戳写入确认保障后台读写可靠性，支持光标跟随的中文 CJK 输入法合成；支持将本地文件（≤25 MiB）拖入画面或直接 `Ctrl/⌘+V` 粘贴电脑截图上传（同名原子 `_1` 去重 + Android 10–17 真实 MediaStore URI 媒体库扫描）。
- **本地纵深安全加固**：一次性引导凭据 `/?boot=<nonce>` 换取端口隔离的 `HttpOnly; SameSite=Strict` 会话 Cookie（`droiddom_sid_<port>`），用户态目录强制 `0700` 私有权限，跨设备写操作执行 `(sessionEpoch, expectedSerial)` 双重围栏校验，设备与安装器采用内核级 `OsFileLock` 独占文件锁，`file rm` 具备原子符号链接与系统目录保护，CDP 网页采集自动脱敏密码与敏感输入字段。

---

## 下载与快速开始

### 1. Windows 免命令行双击即用（零配置）

前往 [**GitHub Releases**](https://github.com/hexwander/droid-dom/releases) 下载 [`droiddom-windows-x86_64.zip`](https://github.com/hexwander/droid-dom/releases)（ARM64 电脑请下载 `droiddom-windows-aarch64.zip`）：

- **解压即用（100% 离线）**：解压 `.zip` 后直接双击 **`droiddom.exe`**。压缩包内已随附官方精简版 `adb.exe`（含 `AdbWinApi.dll` 与 `AdbWinUsbApi.dll`），无需安装 Android Studio 即可直接弹出 60fps 透明悬浮舱（若尚未插入 USB 手机，将直接打开 **Devices & Wi-Fi** 无线配对面板）。
- **单文件随处运行**：你也可以仅将单个 `droiddom.exe` 复制到桌面等任意位置直接双击——若本机未检测到 `adb.exe`，将弹出原生提示框，一键通过 HTTPS 下载校验官方 Google Platform-Tools（约 7 MB）至 `%LOCALAPPDATA%\droiddom\platform-tools`。
- *Windows SmartScreen 提示*：社区预编译可执行文件暂未附带商业代码签名证书；若首次双击出现“Windows 已保护你的电脑”，点击 **更多信息 → 仍要运行**（或在 PowerShell 执行 `Unblock-File .\droiddom.exe`）即可。

### 2. 一键命令行安装（SHA-256 完整性校验）

安装脚本会自动拉取并校验 [`SHA256SUMS.txt`](https://github.com/hexwander/droid-dom/releases)，将 `droiddom` 与内置精简版 `adb` 原子安装至 `~/.droiddom/bin`。

**Windows (PowerShell)** *（支持运行中二进制安全替换；写入用户 `PATH` 时严格保留 `REG_EXPAND_SZ` `%VAR%` 变量展开类型）*：
```powershell
irm https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.ps1 | iex
```

**macOS & Linux**：
```bash
curl -fsSL https://raw.githubusercontent.com/hexwander/droid-dom/main/scripts/install.sh | bash
```

### 3. 各平台预编译发布包一览（Windows / macOS / Linux）

| 平台与架构 | 发布包文件名 | 内置组件与运行说明 |
| :--- | :--- | :--- |
| **Windows x64** | `droiddom-windows-x86_64.zip` | `droiddom.exe` + 官方 `adb.exe`、`AdbWinApi.dll`、`AdbWinUsbApi.dll`（Win 10/11 自带 WebView2） |
| **Windows ARM64** | `droiddom-windows-aarch64.zip` | 原生 ARM64 `droiddom.exe` + 官方 `adb.exe`（通过 Windows ARM64 x64 仿真无缝运行） |
| **macOS Apple Silicon** | `droiddom-macos-aarch64.tar.gz` | 原生 `droiddom` + 通用架构 `adb`（macOS 自带 WKWebView） |
| **macOS Intel** | `droiddom-macos-x86_64.tar.gz` | 原生 `droiddom` + 通用架构 `adb` |
| **Linux x64** | `droiddom-linux-x86_64.tar.gz` | 原生 `droiddom` + `adb` *（Linux `aarch64` 请参考文末从源码构建）* |

- **macOS Gatekeeper 提示**：若通过浏览器手动下载解压 `.tar.gz`（而非使用 `install.sh`），首次运行前请清除隔离属性：
  ```bash
  xattr -cr ./droiddom ./adb && chmod +x ./droiddom ./adb
  ```
- **Linux 桌面运行环境**：原生透明悬浮窗依赖 `webkit2gtk-4.1`（如 `sudo apt install libwebkit2gtk-4.1-0`）及活动 X11/Wayland 会话；若未安装 `webkit2gtk-4.1`，`droiddom live` 会自动回退至本地支持 WebCodecs 的 Chromium/Edge 浏览器标签页。

### 4. 一条命令接入 11 款 AI 编程客户端（`droiddom connect`）

自动写入 `SKILL.md` 并无损合并 stdio MCP 配置（完整保留用户自定义 `env`、超时参数与 TOML 注释，自动生成 `*.droiddom.bak` 备份），开箱支持 **11 款主流客户端**：**Claude Code**、**OpenAI Codex**、**Cursor**、**Windsurf**、**Kimi Code**、**OpenCode**、**Antigravity**、**Claude Desktop**、**Grok CLI**、**CC-Switch** 与 **OpenClaw**：

```bash
# 查看本机已检测到的 AI 客户端、SKILL.md 与 MCP 配置状态
droiddom connect status

# 方式 A：以默认无头 MCP 模式接入所有已安装客户端（0% 窗口/GPU 开销；手动运行 `droiddom live` 时仍可实时看到光标与回放）
droiddom connect all

# 方式 B：以 60fps 可视化悬浮舱模式接入所有客户端（首次调用 Android 工具时按需弹出悬浮窗，MCP 退出自动回收）
droiddom --visual connect all

# 也可单独指定任意客户端（`claude-code`、`codex`、`cursor`、`windsurf`、`kimi-code`、`opencode`、`antigravity`、`claude-desktop`、`grok`、`cc-switch`、`openclaw`）：
droiddom --visual connect cursor
droiddom --visual connect codex
```

<details>
<summary><b>手动配置 MCP 示例（Claude Code、Codex、Cursor、Windsurf、Claude Desktop）</b></summary>

#### Claude Code
```bash
# 可视化模式（若需纯无头模式请将 "--visual" 改为 "--headless"）：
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
*（纯无头零弹窗模式请使用 `["mcp", "--headless"]`。）*

</details>

---

## 60fps 透明桌面悬浮舱（`visual` 模式）

执行 `droiddom live`（或在 Windows 上直接双击 `droiddom.exe`，或开启 `droiddom mode visual`）即可启动逐像素 Alpha 透明桌面悬浮窗，底层由手机端硬件 `MediaCodec` H.264（Android 14–17+ 走 `DisplayManager`，Android 10–13 自动回退 `SurfaceControl`）与桌面端 GPU `WebCodecs`（`hardwareAcceleration: "prefer-hardware"`）驱动。

| 指针轨迹与按需 GPU 动效 | `X-Ray @ref` 线框与 `Trace` 抽屉 | 人工接管与安全闸门 (`handoff`) |
| :---: | :---: | :---: |
| <img src="docs/assets/droiddom_live_agent_aura.png" width="280" alt="AI 指针轨迹与动作动效" /> | <img src="docs/assets/droiddom_live_xray_hud.png" width="380" alt="X-Ray 线框叠加与步骤耗时抽屉" /> | <img src="docs/assets/droiddom_live_handoff.png" width="280" alt="琥珀色人工接管状态" /> |
| 仅在执行动作时渲染 GPU 光晕、指针轨迹与目标框高亮（静态画面 0fps 空载） | `Ctrl/⌘+Shift+X` 切换只读 `@ref` 线框；`Ctrl/⌘+Shift+I` 展开 `Trace` / `Devices` / `Settings` | `<1ms` 触控抢占或 `droiddom handoff` 切换为琥珀色并以 `[DROID_USER_IN_CONTROL]` 阻断后台调用，点 **Resume** 恢复 |

### Live Deck 键鼠快捷键参考表

在悬浮舱内随时按 `Alt+/`（或点击右侧工具栏 `?` 按钮）即可呼出交互式速查浮层。*（macOS 界面自动将 `Alt` 显示为 `⌥`、将 `Ctrl` 显示为 `⌘`；`Ctrl/⌘+*` 组合键同时兼容 `Ctrl` 与 `⌘`。）*

| 快捷键 | 功能说明 |
| :--- | :--- |
| `Alt+O` | **息屏投屏 / 唤醒亮屏**智能切换（关闭手机物理 OLED 屏幕的同时保持 60fps 投屏与 DOM 操控） |
| `Alt+Shift+O` | **显式唤醒手机屏幕**（强制恢复物理屏幕亮屏） |
| `Alt+P` | **电源键** *（防误触 SOS 保护：自动屏蔽长按连发，杜绝触发 Android 连按 5 次紧急呼救）* |
| `Alt+R` | **顺时针旋转屏幕 90°**（退出悬浮舱时自动解锁并恢复传感器 `Auto-rotate`） |
| `Alt+F` / `Alt+W` | **切换显示器自适应放大** / **重置 `100%` 原始缩放** *（仅原生悬浮窗生效）* |
| `Alt+N` / `Alt+Shift+N` | **展开** / **收起** Android 系统通知栏 |
| `Alt+H` / `Alt+B` / `Alt+S` / `Alt+M` | **主屏 Home** / **返回 Back** / **多任务切换 Recents** / **菜单 Menu** |
| `Alt+↑` / `Alt+↓` | **音量加** / **音量减** *（支持按住连发调节）* |
| `Ctrl/⌘+C` / `Ctrl/⌘+X` / `Ctrl/⌘+A` | **手机复制 → 电脑** / **手机剪切 → 电脑** / **手机端全选** *(聚焦手机画面时生效)* |
| `Ctrl/⌘+V` | **向手机粘贴电脑文本**（≤256 KiB）或**直接将剪贴板截图/图片上传至手机** *(聚焦手机画面时生效)* |
| `Ctrl/⌘+Shift+V` | **仅将电脑文本同步至手机剪贴板**（不触发粘贴）*(聚焦手机画面时生效；Settings 面板亦提供快捷按钮)* |
| `Ctrl/⌘+Shift+I` | 展开 / 收起三标签**检查抽屉**（`Trace` · `Devices & Wi-Fi` · `Settings`） |
| `Ctrl/⌘+Shift+X` | 开关只读 **X-Ray `@ref` DOM** 语义线框（走 `snapshot_readonly`，绝不污染 Agent 的 `@ref` 世代） |
| `Alt+Esc` / `Ctrl/⌘+Shift+Esc` | **释放手机键盘焦点**，退回桌面窗口控件导航 |
| `Alt+/`（或 `?` 按钮） | 开关**快捷键速查表**浮层 |
| **鼠标右键** *(手机画面上)* | **返回 Back** —— 若手机处于息屏状态则**自动唤醒亮屏** *（Settings 中可开关，默认开启）* |
| **鼠标中键** *(手机画面上)* | **主屏 Home** *（Settings 中可开关，默认开启）* |
| **左键点击 / 长按 (`>450ms`) / 拖拽 / 滚轮** | **点击** / **长按** / **实时滑动** / **方向滚动** |
| **拖拽文件或图片至手机画面** | 上传文件（≤25 MiB）：图片存入 `/sdcard/Pictures/DroidDOM/`（`_1` 自动去重 + MediaStore 刷新），其余存入 `/sdcard/Download/DroidDOM/` |

---

## CLI 命令参考与 4 级 ADB 托管

### 零冲突 4 级 ADB 解析链

为彻底杜绝与 Android Studio 或终端既有 `adb server` 发生 `adb server version mismatch` 互杀，`droiddom` 按严格优先级定位 `adb`，并在并发指令前预热冷启动 `adb` 服务（校验 `000chost:version` `OKAY` 握手）：

1. **`DROIDDOM_ADB` 环境变量（`env`）** —— 显式路径覆盖（无效时立即报错并给出对应系统的修复/取消命令；`doctor --fix` 绝不静默覆盖损坏的显式配置）。
2. **系统 `PATH` 与 SDK（`path`、`sdk_scan`）** —— 优先复用 `PATH`、`ANDROID_HOME` / `ANDROID_SDK_ROOT` 及常见 SDK / Homebrew / Scoop / Chocolatey 中的 `adb`。
3. **发布包同目录内置 ADB（`bundled_sibling`）** —— 预编译压缩包或一键安装脚本部署在 `droiddom` 同目录的官方精简版 `adb`。
4. **按需托管下载（`cached_download`）** —— 默认强制 HTTPS 下载至 `%LOCALAPPDATA%\droiddom\platform-tools`（Windows）或 `~/.droiddom/platform-tools`（macOS/Linux），由 `OsFileLock` 并发锁、可选 SHA-256 摘要校验与 Zip-Slip 路径检查保护。

```bash
# 仅校验宿主机 ADB 解析状态（无需连接手机即可返回 0 与结构化 JSON）
droiddom doctor --host-only --json

# 完整检查宿主机 ADB + 已连接真机框架能力与热连接回环延迟（--fix 可在缺失 ADB 时自动下载托管版）
droiddom doctor
droiddom doctor --fix

# 手动安装或刷新托管版官方 Platform-Tools（支持自定义 HTTPS 镜像源或本地离线 .zip + SHA-256 强校验）
droiddom setup-adb
droiddom setup-adb --url "https://mirror.example.com/platform-tools-win.zip" --sha256 "<64位十六进制SHA256>" --force
```

### 常用 CLI 工作流

```bash
# 前台启动 60fps 透明悬浮舱，或切换后台持久化运行模式
droiddom live
droiddom mode visual              # 启动单机隔离端口的后台 60fps 悬浮舱（`mode status` / `mode headless`）

# 语义 @ref DOM 观测与 <10ms 交互（多机并行时可通过 `-s <serial>` 或 `DROIDDOM_SERIAL` 指定设备）
droiddom open "https://news.ycombinator.com"
droiddom snapshot --wake          # Z-order 遮挡剔除后的 @ref 树（`--diff` 输出增量，`--cdp` 拼接 WebView DevTools DOM）
droiddom click 14 --label "打开头条文章"
droiddom type 22 "droiddom" --clear --submit --label "搜索"
droiddom scroll 6 down            # down | up | left | right | forward | backward
droiddom tap 540 1200             # 物理屏幕像素坐标
droiddom swipe 540 1800 540 600 260
droiddom key back                 # enter | back | home | recents | del | esc | tab | space | up/down/left/right
droiddom screenshot ./screen.jpg  # 内存级 SurfaceFlinger 抓图（~40ms），输出 physical/image/scale/rotation 元数据

# 息屏投屏、屏幕旋转与人机协同接管
droiddom screen-power off         # 关闭物理 OLED 屏幕并保持 60fps 投屏与 DOM 在线（`screen-power on` 恢复亮屏）
droiddom rotate toggle            # toggle | 0 | 90 | 180 | 270 | auto
droiddom handoff "请在手机上完成二次验证，完成后点击 Resume" --wait --timeout 300
droiddom resume

# 多设备发现、Android 11+ 无线调试、应用管理、剪贴板、文件传输与舰队诊断
droiddom devices --json           # 被动快速列出所有 ADB 设备（USB/Wi-Fi 传输类型、状态、机型、系统版本、hw_serial）
droiddom wifi enable              # 一键 USB 转 Wi-Fi（`adb tcpip 5555` + 自动无线连接）
droiddom wifi pair 192.168.1.50:37829 482910   # Android 11+ 配对弹窗 IP:端口 + 6 位配对码
droiddom wifi connect 192.168.1.50:41567       # Android 11+ 无线调试主界面连接 IP:端口
droiddom wifi disconnect 192.168.1.50:41567    # 断开宿主机无线连接（`wifi disable` 执行 `adb usb` 关闭设备端 5555 监听）
droiddom app list                 # `app current`、`app info <pkg>`、`app stop <pkg>`、`app clear <pkg>`、`app install <apk>`
droiddom clipboard set "验证码: 482910" && droiddom clipboard get
droiddom file push ./photo.png    # Android 10-17 自动扫描 MediaStore URI（另有 `file pull`、`file ls`、防符号链接穿越 `file rm`）
droiddom fleet list --json        # 多机并行延迟与 ROM 检测（`fleet stop-all`、`fleet compat-report`）
droiddom sys logcat --crash -n 60 # `sys notifications`、`sys quick-settings`、`sys collapse`、`sys prop`、`sys shell`
```

---

## 原生 MCP 服务端（20 个工具）

`droiddom mcp` 提供标准 stdio JSON-RPC 2.0 服务（自动识别兼容 `2025-03-26` 换行帧与 `Content-Length` 帧），内置 **20 个原子工具**：

- **界面感知、交互与人机接管（14 个）**：
  - `android_list_devices` *（默认 `probe: false` 被动快速探测：不拉起设备端守护进程，完整保留 `device`/`offline`/`unauthorized` 条目；传入 `probe: true` 执行多机并行 RTT 与 ROM 探测；返回 `{ adb: { path, source }, probed, devices: [...] }`）*
  - `android_set_mode` *（切换 `"visual"` 或 `"headless"`，支持按 `serial` 单机覆盖；拒绝关闭处于人工接管中的窗口）*
  - `android_control_status` *（查询当前 `agent` / `user` / `handoff` 控制权状态）*
  - `android_open` *（打开 URL、系统设置别名、包名、Activity 组件或应用关键词）*
  - `android_snapshot` *（MCP 进程内按设备内存隔离 `@ref` 与 epoch；保留息屏投屏状态；在人工接管/handoff 期间**受隐私闸门保护**，返回 `[DROID_USER_IN_CONTROL]`）*
  - `android_click`、`android_type` *(`clear`, `submit`)*、`android_scroll` *(`down`/`up`/`left`/`right`/`forward`/`backward`)*、`android_tap` *(物理像素)*、`android_swipe` *(物理像素)*、`android_key` *(键名或整数键码)*、`android_wake`、`android_handoff` *(`wait`, `timeout_s`)*、`android_webview_eval`
- **设备、媒体与无线 ADB 工具集（6 个）**：
  - `android_screenshot` *（返回内联多模态图像及 `physical`/`image`/`scale`/`rotation` 坐标换算元数据）*
  - `android_clipboard` *（基于常驻守护进程与 Android 10–17 `uid=2000` Binder 桥接的 UTF-8 剪贴板读写）*
  - `android_app` *（`list`、`current`、`info`、`stop`、`clear`［清空应用全部登录态与本地数据］、`install`、`uninstall`）*
  - `android_file` *（带 MediaStore 刷新的 `push`、`pull`、`ls`、防符号链接越界的 `rm`）*
  - `android_wifi_adb` *（`enable`、`pair`、`connect`、`disconnect`、`disable`［`adb usb`］、`ip`）*
  - `android_system` *（`screen_off`、`screen_on`、`rotate`［`toggle|0|90|180|270|auto`］、`notifications`、`quick-settings`、`collapse`、`logcat`、`prop`、限时 `shell`）*

**`@ref` 世代与坐标规范**：
- 快照行格式为 `@id [role:flags] "label" -> url #resource_id (cx,cy)`，每个 `@ref` 均绑定单调递增的 `snapshot_epoch`（界面变化后返回 `STALE_REF`，防止误点旧坐标）。
- `android_tap` 与 `android_swipe` 始终接收**物理屏幕像素坐标**（对应 `screen=WxH`）；根据 `android_screenshot` 截图坐标点击时，请先除以返回的 `scale` 缩放系数。

---

## 语义 `@ref` DOM 架构与混合引擎支持

<div align="center">
  <img src="docs/assets/droiddom_architecture.svg" alt="DroidDOM 宿主机与设备端微内核架构图" width="100%" />
</div>

- **混合 UI 框架与 WebView 深度提取**：融合 `UiAutomation`（`FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES` + `FLAG_REQUEST_ENHANCED_WEB_ACCESSIBILITY`）、Flutter `SemanticsOwner` 22ms 按需唤醒脉冲、窗口与软键盘 Z-order 遮挡剔除、Chromium `AXTree` `Bundle mExtras`（提取 `targetUrl` 与 `chromeRole`），以及可选的抽象域套接字 CDP 拼接（`--cdp`，自动脱敏密码与敏感字段值）。
- **定制浏览器内核识别与视觉兜底**：执行 `open <http/https URL>` 时自动优选已安装的 Chromium 或系统 WebView 浏览器（`Chrome`、`Edge`、`Brave`、`Via`、`Firefox`、`Samsung Internet`），避免落入裁剪了无障碍树的厂商定制内核（如 `McWebViewCore`、`U4`）。若前台处于无语义树的定制浏览器、OpenGL/Vulkan 游戏或 `<canvas>` 画布，`snapshot` 会自动附加 `[Hint]` 诊断提示，并可通过 `screenshot` / `android_screenshot` 在 ~40ms 内完成内存级抓图兜底。
- 关于 Android 15–17 `framework.jar` 反射细节、`uid=2000` 后台剪贴板权限机制及 SELinux 本地回环套接字（`127.0.0.1:27918` / `:27919`）的完整剖析，请参阅 [**`docs/ANDROID_16_17_INTERNALS.md`**](docs/ANDROID_16_17_INTERNALS.md)。

---

## 真机兼容矩阵

- **框架签名实测真机（下表）**：5 台 Android 15–17（`API 35–37`）物理真机已完成框架方法签名转储与实测，覆盖 Root（`adb-root` / `KernelSU`）及**非 Root `shell (uid=2000)`**（`CapEff=0`，SELinux Enforcing `u:r:shell:s0`）双模式，完整报告见 [**`compat-matrix/COMPAT_MATRIX.md`**](compat-matrix/COMPAT_MATRIX.md)。
- **非 Root `shell (uid=2000)` 厂商设置说明**：开启标准 USB 调试即可使用语义快照、截图、UTF-8 剪贴板、应用/文件管理与无线 ADB；若在未 Root 小米 HyperOS/MIUI 上注入点击与输入，需额外开启开发者选项中的**「USB 调试（安全设置）」**（`persist.security.adbinput=1`）；OPPO/一加 ColorOS 需开启**「禁止权限监控」**。
- **API 兼容目标范围**：面向 Android 10–17（`API 29–37`），通过反射回退同时覆盖未 Root `shell (uid=2000)` 与 Root（`adb-root`、`Magisk`、`KernelSU`、`APatch`）权限层级（`API 29–34` 为 API 兼容支持范围，下表未列入其框架签名转储）。

| 设备型号 | Android / API | 系统版本 | 权限模式 | 实测基准与特性验证 |
| :--- | :--- | :--- | :--- | :--- |
| **REDMI K90 Pro Max (`25102RKBEC`)** | Android 17 (`API 37`) | HyperOS 4.0 | **`shell (uid=2000)`** + `adb-root` | **`shell (uid=2000)`（`u:r:shell:s0`、`CapEff=0`）**：实测均耗时 `10.02 ms` / 最佳 `9.30 ms`（对比 `uiautomator` `2347.52 ms` 快 **`234.4x`**、Token 节省 **`95.0%`**），完整通过 UTF-8 剪贴板、截图、应用与文件管理；`adb-root`：120fps Unity 场景 `12.08 ms`（`188x`） |
| **OnePlus 15 (`PLQ110`)** | Android 17 (`API 37`) | ColorOS / OxygenOS 17 | `KernelSU` | 快照 `10.14 ms`，热连接回环 Ping `0.78 ms` |
| **Xiaomi 14 Pro (`23116PN5BC`)** | Android 16 (`API 36`) | HyperOS 3.0 | `adb-root` | Flutter (`SemanticsOwner`) `12.46 ms` 及混合 WebView 提取 |
| **OnePlus Ace 5 Ultra (`PLC110`)** | Android 16 (`API 36`) | ColorOS 16.0 | `adb-root` | 首帧 WebView 唤醒与输入法软键盘遮挡剔除 |
| **OnePlus Ace Pro (`PGP110`)** | Android 15 (`API 35`) | ColorOS 15.0 | `KernelSU` | 60fps H.264 透明桌面悬浮舱与 20 工具 MCP 验证 |

---

## 从源码构建

需安装 **Rust (stable)**、**JDK 17+** 与 **Android SDK**（`build-tools` `d8` + `platforms` `android.jar`；Linux 构建还需安装 `libgtk-3-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev`）：

```powershell
# Windows（编译 ~64 KB droiddom-agent.jar，通过 build.rs 内嵌多尺寸 PE 图标并构建 droiddom.exe）
.\scripts\build-agent.ps1
cargo build --release --locked
```

```bash
# macOS & Linux
bash scripts/build-agent.sh
cargo build --release --locked
```

## 许可证

基于 [MIT License](LICENSE) 开源发布。
