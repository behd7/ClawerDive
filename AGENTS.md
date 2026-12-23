# AGENTS.md — ClawerDive 开发与协作规范

本文件面向所有参与 **ClawerDive** 开发的工程师与 AI Coding Agent。开始修改任何代码之前，请先通读本规范与 [PLAN.md](./PLAN.md)。

---

## 1. 项目定位与核心原则

**ClawerDive** 是一个运行在 Windows 10/11 上的开源实时多模态桌面操控助手（对标 OpenAI Skydive），核心定位：
1. **100% 纯 Rust 技术栈**：禁止引入 Node.js / Electron / Python 运行时依赖；保持极低常驻内存与单二进制分发体验。
2. **模型无关 + 百炼首发**：首版打通阿里云百炼（`Qwen-Omni-Realtime` + `gui-plus` / `qwen3-vl-plus`），但所有模型交互必须严格收口在 `dive-providers` Trait 之后，禁止在业务核心层硬编码特定厂商协议或模型名。
3. **安全优先（Human-in-the-Loop）**：真人输入永远拥有最高优先级；高危操作必须经过安全门控；用户 API Key 与屏幕隐私必须严格保护。
4. **先跑通 B 版（极速精准操控）**：MVP 阶段优先把「感知 → 定位 → 执行 → 验证 → 急停」闭环做到又快又稳，再扩展 Guide 标注和高级视觉特效。

---

## 2. Workspace 架构与依赖红线

规划中的 Cargo Workspace 目录与依赖方向如下（**严禁循环依赖**）：

```text
apps/clawerdive          # 桌面应用入口（托盘、热键、egui 悬浮/设置面板、Direct2D Overlay）
  ├── dive-core          # 状态机、事件总线、任务调度、配置与安全存储
  ├── dive-providers     # RealtimeProvider & GroundingProvider Trait 及各厂商实现
  ├── dive-capture       # WGC 抓屏、帧差/Smart FPS、SIMD 缩放压缩、音频采集/播放/VAD
  ├── dive-windows       # UIA 缓存树、SendInput、DPI V2 坐标换算、物理键鼠急停 Hook
  ├── dive-mcp           # 基于 rmcp 的 MCP Client Manager + Tool Router
  └── dive-safety        # 风险分级引擎、二次确认策略、敏感窗口黑名单
```

### 强制边界规则
- **平台隔离**：`dive-core`、`dive-providers`、`dive-mcp`、`dive-safety` 必须保持平台无关，确保在 Linux/macOS/Windows 上都能通过 `cargo test`。
- **Windows 专属代码隔离**：所有 Win32 / WinRT / COM / WGC / UIA / `SendInput` / Hook 代码必须封装在 `dive-windows`、`dive-capture` 及 `apps/clawerdive` 的 `#[cfg(target_os = "windows")]` 模块中，并对 `dive-core` 暴露纯 Rust Trait（方便编写 Mock 单元测试）。
- **无阻塞异步原则**：严禁在 `tokio` 异步工作线程中直接执行耗时的同步 UIA 遍历、COM 阻塞调用、大图像编码或 `SendInput` 延时；必须派发到专用 OS 线程（COM/Hook 线程）或 `tokio::task::spawn_blocking`。

---

## 3. Windows 底层工程红线（必守！）

以下 7 条是 Windows 桌面操控最容易踩坑的地方，任何 PR / 改动都不得违反：

### 3.1 防自绘死循环（必须排除自身窗口）
- 所有透明 Overlay、悬浮胶囊、提示气泡窗口在创建后，**必须**调用：
  `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`
- 确保用户肉眼可见 AI 浮窗/光标轨迹，但 WGC 抓屏帧中不包含这些覆盖层，避免模型陷入自我视觉反馈循环。

### 3.2 多屏与 DPI 缩放坐标系契约
- 应用启动最早阶段必须声明 **Per-Monitor V2 DPI Awareness**（Manifest + `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`）。
- 所有内部执行坐标统一使用**虚拟桌面物理像素坐标**（注意：副屏在主屏左侧或上方时可能出现**负坐标**）。
- 视觉模型返回的归一化坐标 `[0, 1000]` 换算回物理坐标时，必须基于被截取显示器/窗口的精确物理边界 `(origin_x, origin_y, width, height)` 计算，严禁假设主屏左上角始终是 `(0, 0)` 或缩放恒为 100%。

### 3.3 毫秒级物理抢占（Kill Switch）
- 全局 `WH_MOUSE_LL` 与 `WH_KEYBOARD_LL` 钩子必须运行在拥有独立消息循环（`GetMessageW`）的专用轻量 OS 线程上，回调内**严禁**做耗时操作或持重锁（否则 Windows 会静默卸载低级钩子）。
- 必须检查 `MSLLHOOKSTRUCT.flags` 的 `LLMHF_INJECTED`（以及键盘的 `LLKHF_INJECTED`）：
  - **忽略** AI 自己注入的事件；
  - **立即响应**真人物理鼠标移动（超过微小防抖阈值，如 15px）或 1 秒内双击 `Esc`，在 **20ms 内**触发全局 `CancellationToken` 清空动作队列并中断模型当前响应。

### 3.4 中文与任意文本输入规范
- 严禁依赖模拟按键 `VK_*` 直接打英文/中文导致输入法状态错乱。
- 短文本通过 `SendInput` + `KEYEVENTF_UNICODE` 注入；长文本或多行文本采用「保存原剪贴板 → 写入目标文本 → `Ctrl+V` → 短暂延迟后恢复原剪贴板」策略（并处理剪贴板锁定重试）。

### 3.5 COM 与 UIA 性能纪律
- UIA 遍历必须在正确的 COM 线程模型下运行，且查询控件树时**优先使用 `IUIAutomationCacheRequest` 批量预取属性**（Name, ControlType, BoundingRectangle, AutomationId, IsEnabled, IsOffscreen），避免逐节点跨进程 COM 往返拖慢到秒级。
- 只提取可交互或含关键语义的可见节点，对整树深度和节点数量设置硬上限（如超时 80ms / 最多 150 个核心节点）。

### 3.6 透明覆盖层焦点纪律
- 全屏 Overlay 必须设置 `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE`，绝对不能抢走用户或 AI 正在输入的目标窗口焦点。

### 3.7 UIPI 权限边界处理
- 普通权限进程无法向管理员（Elevated）窗口发送 `SendInput`。调用 `SendInput` 或探测到前台窗口权限高于当前进程时，必须显式返回结构化错误 `ElevationRequired` 并提示用户，严禁静默失败假装点击成功。

---

## 4. 模型、协议与 MCP 开发规范

### 4.1 Provider 抽象纪律
- `dive-providers` 暴露两个核心 Trait：
  - `RealtimeProvider`：负责双向实时流（连接、会话配置、音频/图像帧推送、文本输入、事件流订阅、Function Call 结果回传、打断与重连）。
  - `GroundingProvider`：负责给定高清图像帧 + 目标描述，返回归一化坐标/边界框与置信度。
- 首版实现阿里云百炼：
  - Realtime：`qwen3.8-omni-flash-realtime`（WebSocket，支持可配置 `workspace_id`、地域域名、`model` 名、VAD 模式）。
  - Grounding：`gui-plus` / `qwen3-vl-plus`（OpenAI 兼容接口，`[0, 1000]` 坐标解析）。
- **严禁硬编码模型名与 URL**：模型名、Base URL、地域均需支持在配置文件中覆盖。

### 4.2 MCP 扩展与工具预算控制
- 使用 `rmcp` 实现 MCP Client，支持 `stdio`、`streamable-http`、`sse` 传输。
- **工具数量保护**：Realtime 会话的 `session.update` 中注册的工具总数应控制在合理范围（建议默认常驻 ≤ 16 个，含核心桌面原语 + 置顶 MCP 工具 + `discover_mcp_tools` 元工具），避免大量外部 MCP Schema 导致实时语音延迟暴涨或调用幻觉。

### 4.3 密钥与隐私安全
- **严禁**把真实 API Key、WorkspaceId、截屏图片、用户敏感剪贴板内容写入代码仓库或明文日志。
- 日志（`tracing`）必须对 `Authorization` Header、API Key 字段脱敏。
- 本地持久化 API Key 在 Windows 上使用 DPAPI（`CryptProtectData`）或 Windows Credential Manager；开发测试期间优先从环境变量（`DASHSCOPE_API_KEY`、`DASHSCOPE_WORKSPACE_ID`）读取。

---

## 5. 代码风格与工程实践

- **Rust Edition**：使用 Rust 2021 或 2024（以 Workspace 根 `Cargo.toml` 为准，全仓统一）。
- **错误处理**：
  - 库 crate（`crates/*`）统一使用 `thiserror` 定义清晰的领域错误枚举；
  - 应用层（`apps/clawerdive`）可使用 `anyhow`。
  - 禁止在生产路径随意使用 `.unwrap()` / `.expect()`（尤其是在钩子回调、网络反序列化、WGC 帧回调、UIA 节点读取中）。
- **并发与通道**：
  - 音视频帧流使用有界通道（`tokio::sync::mpsc::channel` 或 `watch` / 最新帧覆写策略），**宁可丢旧帧也不允许内存无限堆积**！
  - 全局中断使用 `tokio_util::sync::CancellationToken`。
- **日志与可观测性**：统一使用 `tracing`，为每次动作链路附带 `action_id` 和耗时统计（抓屏耗时、定位耗时、执行耗时、端到端耗时）。

---

## 6. 构建、测试与提交前检查

在 Windows 原生环境开发时，建议执行以下命令验证改动：

```powershell
# 1. 格式检查
cargo fmt --all -- --check

# 2. 静态检查（不允许新引入 warnings）
cargo clippy --workspace --all-targets -- -D warnings

# 3. 单元测试（纯逻辑与 Mock 测试）
cargo test --workspace

# 4. 完整构建
cargo build --workspace
```

### 修改特定模块时的额外自测要求
- 修改 `dive-windows`：必须在真实 Windows 10/11 环境下验证（含 ≥125% DPI 缩放、中英文输入、物理晃动鼠标急停）。
- 修改 `dive-capture`：需确认高分辨率屏下抓屏 + 缩放编码单帧耗时 < 15ms，且连续运行内存无泄漏。
- 修改 `dive-providers`：至少包含协议 JSON 序列化/反序列化单元测试，以及不泄露敏感信息的日志检查。

---

## 7. 给 AI Coding Agent 的协作约定

1. **小步迭代**：严格按 [PLAN.md](./PLAN.md) 的 Phase 顺序推进，先保证当前里程碑可编译、可运行、可验证，再进入下一阶段。
2. **先读后改**：新增 crate 或修改核心 Trait 前，先核对 `PLAN.md` 中的模块边界和数据结构，如有设计变更，同步更新 `PLAN.md`。
3. **测试先行**：对坐标换算、风险分级、事件流解析、Tool Router、MCP 参数转换等纯逻辑模块，必须补充单元测试。
4. **明确标注平台限制**：如果在非 Windows 环境下编写了 `#[cfg(target_os = "windows")]` 代码，必须在交付说明中明确指出哪些部分尚未在 Windows 真机运行验证。
