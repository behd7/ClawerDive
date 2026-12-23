# ClawerDive

> **Windows 开源实时多模态桌面操控助手** —— 灵感源自 OpenAI Skydive，100% 纯 Rust 构建，低内存、高响应，支持自定义 API Key 多模型切换与 MCP 生态扩展。

[![Status](https://img.shields.io/badge/status-planning-blue)](#项目状态)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11-0078D6)](#环境要求)
[![Language](https://img.shields.io/badge/language-Rust-DEA584)](#技术栈)

---

## 核心定位

**ClawerDive** 致力于在 Windows 上提供媲美 Skydive 的实时电脑操控体验，同时保持**开源、轻量、高自由度**：

- **自带 API Key，自由切换模型**：不绑定单一厂商或高价订阅；首版原生打通**阿里云百炼**实时多模态与 GUI 定位模型，底层通过统一 Provider Trait 抽象，后续可扩展智谱、火山方舟、OpenAI、Gemini 及本地 Ollama。
- **快而准的「双脑 + 三级执行」**：
  - **实时多模态大脑（Fast Brain）**：接收连续屏幕画面流 + 语音/文字指令，毫秒级理解意图与对话。
  - **三级精准执行**：`L0 工具快车道（MCP / Shell / 系统原语）` → `L1 Windows UI Automation 语义树（零坐标漂移）` → `L2 专用 GUI 视觉精定位（处理微信/Canvas/自绘软件）`。
- **原生 MCP 扩展**：基于 Rust `rmcp` 加载任意外部 MCP Server（Stdio / Streamable HTTP / SSE），并内置 Tool Router 防止工具过多拖慢实时对话。
- **100% 纯 Rust，极致低开销**：无 Electron / Node.js 运行时负担，目标常驻内存 **15~40 MB**，独立二进制交付。
- **人在回路，安全可控**：底层硬件钩子区分真人输入与 AI 模拟输入——**只要你动一下鼠标或双击 `Esc`，AI 毫秒级停手交还控制权**；高危操作（删除、发送、支付、危险命令）强制二次确认。

---

## 架构概览

```text
用户语音/文字 + WGC 屏幕流 (自适应帧率)
                 │
                 ▼
  ┌─────────────────────────────────────┐
  │ Fast Brain: 实时多模态流模型         │  首版: 阿里云百炼 Qwen-Omni-Realtime
  │ (连续看屏 + 实时语音/文字 + 工具决策) │
  └──────────────────┬──────────────────┘
                     │ Function Calling
     ┌───────────────┼───────────────┐
     ▼               ▼               ▼
[L0 工具快车道]  [L1 UIA 语义树]  [L2 GUI 精定位]
 MCP / Shell /    Windows UIA      高清原图 + 百炼
 系统原语          毫秒级控件框     gui-plus / Qwen-VL
     │               │               │
     └───────────────┴───────────────┘
                     │
                     ▼
   ┌───────────────────────────────────┐
   │ Windows 原生执行与安全护栏         │
   │ SendInput · DPI V2 · 物理键鼠急停  │
   │ 透明点击穿透 Overlay · 高危确认    │
   └───────────────────────────────────┘
```

---

## 模型支持矩阵

| 角色 | Provider | 推荐模型 | 状态 |
| :--- | :--- | :--- | :--- |
| **Fast Brain（实时音视频流）** | 阿里云百炼 (DashScope) | `qwen3.8-omni-flash-realtime` | 首版主推 (Phase 1) |
| **Grounding Brain（GUI 精定位）** | 阿里云百炼 (DashScope) | `gui-plus` / `qwen3-vl-plus` | 首版主推 (Phase 2) |
| **Fast Brain（实时音视频流）** | 智谱 AI | `glm-realtime` | 计划支持 (Phase 3) |
| **Grounding Brain（GUI 精定位）** | 火山方舟 (Volcengine) | `doubao-1.5-ui-tars` | 计划支持 (Phase 3) |
| **通用 / 海外 / 本地** | OpenAI / Gemini / Ollama | Realtime / Live / 通用 VLM | 计划支持 (Phase 3+) |

---

## 技术栈

全栈 100% **Rust**：

- **Win32 / WinRT 底层**：`windows`（微软官方 crate）、`windows-capture`（WGC GPU 抓屏优先，程序化抓屏权限受限时自动回退 DXGI Desktop Duplication）、`uiautomation`（Windows UI Automation）
- **媒体与推理**：`fast_image_resize` + `jpeg-encoder`（高速缩放与 JPEG 编码；`jpeg-encoder` 支持纯 Rust 编码与 AVX2 SIMD，原选的 `zune-jpeg` 仅支持解码）、`cpal` / `wasapi`（低延迟音频）、`ort`（Silero VAD）
- **异步与协议**：`tokio`、`tokio-tungstenite`（Realtime WebSocket）、`reqwest`（HTTP Grounding）、`rmcp`（MCP Client）
- **桌面 UI 与 Overlay**：`tray-icon` + `muda`（系统托盘）、`global-hotkey`（全局热键）、`eframe` / `egui`（悬浮胶囊与设置面板）、Win32 + Direct2D（透明穿透光标/标注层）

---

## 仓库结构（规划）

```text
clawerDive/
├── README.md               # 项目说明（本文件）
├── PLAN.md                 # 详细架构设计、协议规范与开发里程碑
├── AGENTS.md               # 开发者与 AI Coding Agent 协作规范
├── crates/
│   ├── dive-core/          # 状态机、事件总线、配置与密钥管理
│   ├── dive-providers/     # RealtimeProvider & GroundingProvider 抽象与实现
│   ├── dive-capture/       # WGC 屏幕流、帧差自适应、SIMD 压缩、音频采集/VAD
│   ├── dive-windows/       # UIA 树、SendInput、DPI V2 坐标、物理键鼠急停 Hook
│   ├── dive-mcp/           # rmcp MCP Client Manager 与 Tool Router
│   └── dive-safety/        # 风险分级、二次确认门控、敏感窗口隐私黑名单
└── apps/
    └── clawerdive/         # 纯 Rust 桌面入口（托盘、全局热键、悬浮条、Overlay）
```

---

## 环境要求（Windows 开发与运行）

- **操作系统**：Windows 10（版本 1903 / Build 18362 及以上）或 Windows 11（x64）
- **工具链**：
  - Rust Stable（`x86_64-pc-windows-msvc`）
  - Visual Studio Build Tools 2022（勾选「使用 C++ 的桌面开发」与 Windows 10/11 SDK）
- **模型凭证（首版阿里云百炼）**：
  - 阿里云百炼 `API Key`（环境变量 `DASHSCOPE_API_KEY`）
  - 阿里云百炼业务空间 ID（环境变量 `DASHSCOPE_WORKSPACE_ID`，用于 Realtime WebSocket 专属域名）

### Windows 编译加速建议

1. 将项目目录与 `%USERPROFILE%\.cargo`、`%USERPROFILE%\.rustup` 加入 **Windows Defender 排除项**（增量编译可提速 2~3 倍）。
2. Win11 用户推荐将仓库放在 **Dev Drive（ReFS）** 分区。
3. 在 `.cargo/config.toml` 中配置 `lld-link.exe` 替代默认链接器（详见 [PLAN.md](./PLAN.md)）。

---

## 项目状态

当前处于 **架构设计与计划定稿阶段**，即将进入 **Phase 0（Workspace 骨架初始化）** 与 **Phase 1（百炼实时多模态 + Windows 操控最小闭环）**。

- 详细技术方案与里程碑规划：请阅读 [PLAN.md](./PLAN.md)
- 贡献规范、Windows 底层红线与 Agent 开发指南：请阅读 [AGENTS.md](./AGENTS.md)

---

## 安全声明

ClawerDive 具备读取屏幕内容与模拟鼠标键盘操作的能力。请务必：
- 仅在受信任的个人环境中使用并保管好自己的 API Key；
- 勿关闭默认的高危操作确认门控与紧急物理打断开关；
- 处理密码、银行账户或涉密资料时暂停实时推流或将相关应用加入隐私黑名单。
