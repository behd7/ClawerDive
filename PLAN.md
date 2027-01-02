# ClawerDive 架构与开发计划（PLAN.md）

> 版本：v0.1（初版定稿）  
> 目标平台：Windows 10 (1903+) / Windows 11 (x64)  
> 技术栈：100% 纯 Rust  
> 首版模型路线：阿里云百炼（`Qwen-Omni-Realtime` + `gui-plus` / `qwen3-vl-plus`）  
> 首版目标：**B 版本（实时语音/文字 + 极速精准操控 Windows + MCP 扩展 + 多模型切换）**

---

## 1. 产品目标与设计哲学

### 1.1 目标定位
打造一款**个人/开源、高自由度、极低资源占用**的 Windows 版 Skydive 桌面 AI 助手：
- 用户填写自己的自定义 API Key（首版支持阿里云百炼），即可通过**实时语音或文字**让 AI 持续观察桌面并**快速、准确地操纵电脑**。
- 原生支持 **多模型切换** 与 **MCP Server 扩展**，既能靠 GUI 点鼠标打字，也能走 MCP/系统工具快车道直接完成复杂任务。
- 目标指标（MVP 完成后）：
  - 常驻空闲内存：**15 ~ 40 MB**
  - 单帧抓屏 + 缩放 + JPEG 编码延迟：**< 15 ms**
  - L1 UIA 控件定位延迟：**< 30 ms**
  - L2 视觉精定位（含网络 RTT）：**350 ~ 800 ms**
  - 真人物理键鼠抢占急停延迟：**< 20 ms**

### 1.2 核心架构原则
1. **双脑分层（Fast Brain + Grounding Brain）**：实时全双工多模态模型负责“听、看大局、决策、对话、发工具指令”，不强迫它直接裸猜像素坐标；精准点击交给 `UIA 语义树 + 专用 GUI Grounding 模型`。
2. **能走工具就不点像素（L0 > L1 > L2）**：优先用 MCP/系统命令直接完成，其次走 Windows UIA 精确控件定位，最后走高清图视觉精定位兜底。
3. **流式有界背压**：音视频帧流采用“保留最新帧 / 丢弃陈旧帧”策略，绝不因网络抖动导致内存飙升或模型看到过时画面。
4. **安全第一与零死循环**：硬件级物理输入抢占、高危二次确认、`WDA_EXCLUDEFROMCAPTURE` 排除自绘图层。

---

## 2. 整体系统架构与状态机

### 2.1 分层架构图

```mermaid
flowchart TB
    subgraph Input["采集层 (dive-capture)"]
        WGC["WGC GPU 抓屏 + 帧差/Smart FPS"]
        MIC["WASAPI 麦克风 + Silero VAD"]
    end

    subgraph Core["核心编排层 (dive-core)"]
        SM["会话与动作状态机"]
        BUS["有界事件总线"]
        CFG["配置 & DPAPI 密钥存储"]
    end

    subgraph Providers["多模型接入层 (dive-providers)"]
        RT["RealtimeProvider\n首版: 阿里云百炼 Qwen-Omni-Realtime"]
        GR["GroundingProvider\n首版: 阿里云百炼 gui-plus / Qwen-VL"]
    end

    subgraph Tools["混合定位与工具层"]
        L0["L0 工具快车道\ndive-mcp (rmcp) + 系统原语"]
        L1["L1 Windows UIA 语义树\ndive-windows (CacheRequest)"]
        L2["L2 视觉精定位\n高清原图 -> GroundingProvider"]
    end

    subgraph Exec["执行与安全层 (dive-windows + dive-safety)"]
        SAFE["风险分级 & 高危确认门控"]
        ACT["SendInput (Unicode / DPI V2)"]
        HOOK["WH_MOUSE_LL / WH_KEYBOARD_LL\n物理抢占急停 (<20ms)"]
        SPK["WASAPI 语音播放"]
    end

    subgraph UI["纯 Rust 桌面层 (apps/clawerdive)"]
        TRAY["系统托盘 + 全局热键"]
        HUD["egui 悬浮胶囊 & 设置/MCP 面板"]
        OVL["Win32 + Direct2D 透明穿透 Overlay\n(WDA_EXCLUDEFROMCAPTURE)"]
    end

    WGC -->|"自适应 JPEG 帧"| RT
    MIC -->|"16kHz PCM 流"| RT
    RT <-->|"WebSocket 双向事件 / Function Call"| SM
    SM --> L0
    SM --> L1
    L1 -->|"未命中/低置信度"| L2
    L2 <--> GR
    L0 --> SAFE
    L1 --> SAFE
    L2 --> SAFE
    SAFE -->|"放行/用户确认"| ACT
    ACT -->|"触发观察期补帧"| WGC
    HOOK -->|"真人移动/双击Esc"| SM
    RT -->|"音频流"| SPK
    SM <--> UI
```

### 2.2 核心会话状态机

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Listening: 全局热键 / 托盘唤醒
    Listening --> Thinking: 收到语音断句或文字指令
    Thinking --> ToolRouting: 收到 Function Call
    ToolRouting --> Grounding: 需要桌面元素定位 (L1->L2)
    ToolRouting --> Confirming: 命中高危风险规则
    ToolRouting --> Acting: 低风险工具/L0 快车道
    Grounding --> Confirming: 命中高危操作 (发送/删除/支付等)
    Grounding --> Acting: 低风险 GUI 操作
    Confirming --> Acting: 用户确认放行
    Confirming --> Listening: 用户拒绝 (回传拒绝结果给模型)
    Acting --> Verifying: 执行完成，触发 Smart FPS 验证帧
    Verifying --> Thinking: 模型收到 tool_output + 最新画面继续下一步
    Verifying --> Listening: 任务完成
    Thinking --> Aborted: 真人物理抢占 / 双击 Esc
    Grounding --> Aborted: 真人物理抢占 / 双击 Esc
    Acting --> Aborted: 真人物理抢占 / 双击 Esc
    Aborted --> Listening: 清空动作队列并中断模型输出
    Listening --> Idle: 用户暂停 / 退出会话
```

---

## 3. 纯 Rust 技术栈与 Crate 选型

| 层级 | 模块 | 推荐 Crate | 选型理由 |
| :--- | :--- | :--- | :--- |
| **异步运行时** | 全局 | `tokio` + `tokio-util` | 成熟异步生态，`CancellationToken` 做毫秒级急停 |
| **Windows API** | `dive-windows` | `windows`（官方 crate） | 完整 Win32/WinRT/COM 绑定，零中间层黑盒 |
| **屏幕流采集** | `dive-capture` | `windows-capture` | 基于 WGC（Windows Graphics Capture），GPU 采集低 CPU 占用，支持窗口/显示器选择；当程序化 WGC 被系统权限策略拒绝（如 Windows 11 24H2+/26H2 对未打包应用返回 `E_ACCESSDENIED`）时自动回退到同一 crate 的 DXGI Desktop Duplication 后端 |
| **图像处理** | `dive-capture` | `fast_image_resize`, `jpeg-encoder` | SIMD 高速缩放与 JPEG 编码，纯 Rust 易编译；原选的 `zune-jpeg` 仅支持解码，故改用支持 BGRA/RGBA 与 AVX2 SIMD 的 `jpeg-encoder` |
| **音频采集/播放** | `dive-capture` | `cpal`（或 `wasapi`）+ `rubato` | 低延迟音频 I/O + 重采样至 16kHz Mono PCM |
| **本地 VAD** | `dive-capture` | `ort` (ONNX Runtime) + Silero VAD | 端侧语音活动检测，省上行流量（Phase 1 可先用百炼 `server_vad`/`semantic_vad`） |
| **UI Automation** | `dive-windows` | `uiautomation` / `windows` UIA3 | 批量缓存属性提取，毫秒级获取控件树 |
| **网络与实时流** | `dive-providers` | `tokio-tungstenite` (rustls), `reqwest` | 轻量 TLS、无 OpenSSL 编译坑 |
| **MCP 生态** | `dive-mcp` | `rmcp` | 官方生态 Rust MCP SDK，支持 Stdio / Streamable HTTP / SSE |
| **序列化与配置** | `dive-core` | `serde`, `serde_json`, `toml`, `schemars` | 强类型配置与 Tool Schema 自动生成 |
| **日志与诊断** | 全局 | `tracing`, `tracing-subscriber` | 结构化链路日志与各阶段耗时追踪 |
| **桌面 UI** | `apps/clawerdive` | `tray-icon`, `muda`, `global-hotkey`, `eframe`/`egui` | 纯 Rust、低内存、编译快，无 WebView2/Node 依赖 |
| **透明 Overlay** | `apps/clawerdive` | `windows` (Win32 + Direct2D) | 60fps 极低内存绘制光标轨迹、点击涟漪与高亮框 |

---

## 4. 阿里云百炼（DashScope）首版接入方案

使用**同一个阿里云百炼 API Key**即可同时驱动 Fast Brain 与 Grounding Brain：

### 4.1 Fast Brain：`Qwen-Omni-Realtime`（WebSocket 全双工流）
- **连接地址（可配置地域与模型）**：
  ```text
  wss://{workspace_id}.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime
  ```
- **鉴权 Header**：
  - `Authorization: Bearer <DASHSCOPE_API_KEY>`
- **会话初始化（`session.update`）**：
  - `modalities`: `["text", "audio"]`（支持纯文字模式切换为 `["text"]` 省费用）
  - `input_audio_format`: `"pcm"`（16kHz, 16-bit signed LE, Mono）
  - `turn_detection`: 支持 `semantic_vad` / `server_vad`（可配置灵敏度）
  - `tools`: 注册 ClawerDive 核心桌面原语 + 置顶 MCP 工具 + `discover_mcp_tools`
- **上行流协议**：
  - 语音块：`{"type": "input_audio_buffer.append", "audio": "<base64_pcm>"}`
  - 桌面画面帧：`{"type": "input_image_buffer.append", "image": "<base64_jpeg>"}`
  - 文字指令（B 版可纯文字操作）：`conversation.item.create` + `response.create`
- **下行事件处理**：
  - 文本/音频增量流 → 实时字幕显示 & WASAPI 播放
  - `response.function_call_arguments.done` → 解析工具名与参数 → 交由状态机路由执行 → 通过 `conversation.item.create`（`type: "function_call_output"`）回传结果并触发 `response.create`
- **Smart FPS 推帧策略**（省 Token 且保实时）：
  - 空闲静止：检测到帧差（缩略图像素变化率 < 阈值）时仅每 2~3 秒推 1 帧（720p, JPEG Q=65）；
  - 语音说话期间：1~2 FPS；
  - 动作执行后观察期（2 秒内）：在 `+250ms`、`+700ms`、`+1400ms` 推送验证帧（1080p, JPEG Q=75），确保模型看清弹窗与状态变化。
- **长连接自动续传（Session Rollover）**：
  - 监控单连接时长（如接近 10 分钟或上下文接近阈值时），在 `Idle/Listening` 间隙静默建立新连接并注入近期任务摘要，防止断线中断任务。

### 4.2 Grounding Brain：百炼 `gui-plus` / `qwen3-vl-plus`（L2 精定位）
- **接口**：OpenAI 兼容 Chat Completions
  ```text
  POST https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions
  ```
- **触发条件**：仅当 L1 UIA 未找到目标或匹配置信度低于阈值时触发（或目标为图像/Canvas/自绘界面）。
- **坐标协议**：
  - 发送当前高清原图帧（保持纵横比，长边 ≤ 1920）+ 目标描述 Prompt（可选附带窗口上下文）；
  - 解析模型返回的 `[0, 1000]` 归一化坐标 `[x_min, y_min, x_max, y_max]` 或中心点 `[x, y]`；
  - 按被截屏显示器的物理边界精确映射回虚拟桌面物理像素坐标：
    ```text
    phys_x = monitor.origin_x + round(norm_x * monitor.width  / 1000.0)
    phys_y = monitor.origin_y + round(norm_y * monitor.height / 1000.0)
    ```

### 4.3 多模型切换抽象（`dive-providers`）
所有模型接入严格实现以下两个 Trait，方便 Phase 3 快速扩展其他厂商：
- `RealtimeProvider`：
  - Phase 1：`DashScopeQwenRealtime`（阿里云百炼）
  - Phase 3：`ZhipuGlmRealtime`（智谱 GLM-Realtime）、`OpenAiRealtime`、`GeminiLive`、`HttpVlmFallback`（用普通 VLM 兼容任意仅支持 HTTP 的模型）
  - 已提前落地（Phase 1E）：`openai_compat_vlm`（OpenAI 兼容 Chat Completions 多模态 HTTP 流式适配器，支持 `deepseek-v4.1-flash-1214` 等 VLM 与并行工具调用）
- `GroundingProvider`：
  - Phase 2：`OpenAiCompatGrounding`（一套实现直接通吃百炼 `gui-plus`/`qwen3-vl-plus`、火山方舟 `UI-TARS`、OpenRouter、本地 Ollama `qwen-vl`！）

---

## 5. 三级混合定位与核心桌面原语

### 5.1 默认暴露给模型的精简桌面原语（8~10 个）
为保持 Realtime 模型决策极速且低幻觉，首版只暴露精简高表达力工具集：

| 工具名 | 参数 | 说明 |
| :--- | :--- | :--- |
| `desktop_click` | `target`, `button` (left/right/double), `window_hint?`, `approx_xy?` | 语义定位点击（自动走 L1 UIA → L2 视觉兜底） |
| `desktop_type` | `text`, `target?`, `press_enter?`, `clear_first?` | 可选先定位聚焦再输入 Unicode 文本 |
| `desktop_hotkey` | `keys` (如 `["ctrl", "s"]`) | 发送系统/应用组合快捷键 |
| `desktop_scroll` | `direction`, `amount`, `target?` | 在目标区域或当前位置滚动 |
| `desktop_drag` | `from_target`, `to_target` | 拖拽操作 |
| `desktop_inspect_ui` | `scope` (foreground/taskbar) | 主动获取前台窗口的精简 UIA 控件列表 |
| `system_open_app` | `name_or_path`, `args?` | 快速启动应用或打开 URL/文件（L0 快车道） |
| `system_clipboard` | `action` (read/write), `text?` | 读写剪贴板（L0 快车道） |
| `system_shell` | `command`, `cwd?` | 执行 PowerShell 命令（受高危策略审查，L0 快车道） |
| `discover_mcp_tools` | `query` | 按需检索并激活外部 MCP Server 工具 |

### 5.2 L1 → L2 定位决策流程
1. **收集前台窗口 UIA 快照**（`IUIAutomationCacheRequest` 批量抓取，超时上限 80ms，最多 150 个可见可交互节点）。
2. **多维打分匹配**（名称精确/子串/拼音模糊匹配 + 控件类型加权 + 若模型给了 `approx_xy` 则结合空间距离加权）：
   - 得分 ≥ 高置信阈值 → 直接采用 UIA 控件中心坐标（或支持时直接 `InvokePattern`），耗时 **< 30ms**！
   - 得分不足 / 前台是自绘界面（微信、Photoshop、游戏、Canvas 等）→ 自动降级 **L2**：抓高清原图异步调用 `GroundingProvider`（百炼 `gui-plus`）返回精确坐标。
3. **平滑光标移动 + 执行 + 涟漪反馈**：执行前将鼠标短暂平滑移到目标点（可选开启，让用户肉眼预判并随时抢占），在 Overlay 上闪一个轻量点击涟漪。

---

## 6. 安全护栏与人机协作

### 6.1 物理抢占急停（最高优先级）
- 专用低级钩子线程监听 `WH_MOUSE_LL` + `WH_KEYBOARD_LL`：
  - 过滤 `LLMHF_INJECTED` / `LLKHF_INJECTED` 标记的 AI 注入事件；
  - 真人鼠标累计位移 > 15px，或 1 秒内双击 `Esc` → 触发全局 `CancellationToken`，**< 20ms** 停止所有执行并中断语音播报。

### 6.2 风险分级门控（`dive-safety`）
| 风险级别 | 涵盖操作示例 | 默认策略 |
| :--- | :--- | :--- |
| **L0 只读/安全** | 滚动、切换标签、查 UI 树、读剪贴板、普通打开应用 | 自动放行 |
| **L1 常规写入** | 搜索框输入、表单填写、点击常规按钮 | Drive 模式下自动放行（Ask 模式需确认） |
| **L2 高危操作** | 点击「删除/发送/支付/转账/清空/卸载/格式化」类目标、执行含破坏性关键字的 `system_shell`、外部发消息类 MCP 工具 | **强制暂停**：Overlay 高亮目标区域 + 胶囊弹窗/语音请求用户确认（允许/拒绝） |

### 6.3 隐私保护
- 支持进程名/窗口标题正则黑名单（默认预置常见密码管理器、隐私浏览器窗口提示）；命中的窗口处于前台时自动暂停向云端推图像帧，并在悬浮条提示「隐私暂停中」。
- API Key 持久化采用 Windows DPAPI 加密，绝不明文落盘或打印到日志。

---

## 7. 配置文件设计预览

### 7.1 主配置（`%APPDATA%\ClawerDive\config.toml`）

```toml
[general]
mode = "drive"                     # "drive" | "ask" | "guide"
hotkey_toggle = "Ctrl+Shift+Space"
language = "zh-CN"

[realtime]
active_provider = "dashscope"

[realtime.providers.dashscope]
kind = "qwen_omni_realtime"
workspace_id = "${DASHSCOPE_WORKSPACE_ID}"
api_key = "${DASHSCOPE_API_KEY}"   # 生产环境由 DPAPI 安全存储接管
endpoint = "wss://{workspace_id}.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime"
model = "qwen3.8-omni-flash-realtime"
vad_mode = "semantic_vad"          # "semantic_vad" | "server_vad" | "manual"
voice = "Cherry"

[grounding]
active_provider = "dashscope_gui"

[grounding.providers.dashscope_gui]
kind = "openai_compat_grounding"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
api_key = "${DASHSCOPE_API_KEY}"
model = "gui-plus"
coord_scale = 1000

[capture]
idle_fps = 0.5
active_fps = 1.5
verify_delays_ms = [250, 700, 1400]
stream_max_width = 1280
grounding_max_width = 1920
jpeg_quality = 70

[safety]
double_esc_abort = true
mouse_override_px = 15
confirm_high_risk = true
privacy_window_patterns = ["(?i)1password", "(?i)bitwarden", "(?i)keepass"]
```

### 7.2 MCP 扩展配置（`%APPDATA%\ClawerDive\mcp_servers.json`）

```json
{
  "mcpServers": {
    "filesystem": {
      "transport": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "C:\\Users\\Public\\Documents"],
      "pinned": true
    },
    "custom-http-tool": {
      "transport": "streamable_http",
      "url": "http://127.0.0.1:8080/mcp",
      "pinned": false
    }
  }
}
```

---

## 8. 分阶段开发里程碑（MVP → 完整版）

### Phase 0：Windows 环境与 Workspace 骨架（1~2 天）
- [x] 在独立 Windows 电脑配置 Rust MSVC 工具链（本机已完成 Rust 1.100.1 stable `x86_64-pc-windows-msvc` 工具链与默认 MSVC 链接器配置；Windows Defender 排除项未启用，`lld-link` 未安装故 `.cargo/config.toml` 仅保留注释模板，均为可选未启用）
- [x] 初始化 Cargo Workspace 及 7 个目录骨架（`dive-core`、`dive-providers`、`dive-capture`、`dive-windows`、`dive-mcp`、`dive-safety`、`apps/clawerdive`）
- [x] 搭建 `tracing` 日志、`config.toml` 加载与环境变量解析
- **验收标准**：`cargo test --workspace` 与 `cargo clippy --workspace -- -D warnings` 全绿。

### Phase 1：B 版最小闭环 CLI —— 看屏 + 百炼实时多模态 + 操控（4~6 天）
- [x] `dive-capture`：实现屏幕抓帧（WGC 优先，创建采集项失败/无权限时自动回退 DXGI Desktop Duplication，保持 `row_pitch` 处理）+ `fast_image_resize` SIMD 缩放 + `jpeg-encoder`（BGRA/RGBA + SIMD）JPEG 编码 + 有界最新帧流（含 Release 真机基准：单帧 copy+resize+encode 处理延迟 < 15ms）
- [x] `dive-windows`：实现 Per-Monitor V2 DPI 适配、`SendInput`（点击/双击/右键/滚动/快捷键/Unicode 输入）、`WH_MOUSE_LL`/`WH_KEYBOARD_LL` 急停 Hook、基础 UIA 树提取（自动验收覆盖纯逻辑单测与只读 `--check-windows`；真实 `SendInput` / 物理急停留待 Phase 1D 联调实测）
- [x] `dive-providers`：实现 `DashScopeQwenRealtime` WebSocket 客户端（连接、`session.update`、推图片帧、文字/语音输入、接收并回传 Function Calling；已完成协议单测与本地回环 WebSocket 集成测试，真实百炼云端 `wss://` 联调留待 Phase 1D 配真实 Key 实测）
- [x] `dive-core`：打通状态机与端到端闭环（已实现 `EventBus`/`ActionId`、`dive-safety` 风险分类器、平台无关 `SessionEngine`、8 个核心桌面原语、Windows 运行时适配与 `--run-cli` 交互闭环，通过 7 项离线端到端 Mock 集成测试；真机百炼凭证与 3 场景实测待主人体验验收）
- [x] Phase 1E 增强（提前落地）：`openai_compat_vlm` 多模态 HTTP 流式适配器（支持 `deepseek-v4.1-flash-1214`、并行工具调用、取消保护与旧图裁剪）、`.env`/`config.local.toml` 自动发现与按激活 Provider 解析环境变量
- [x] Phase 1F 观测增强：滚动脱敏文件日志、有界 JSONL 指标/协议追踪、`MetricsRegistry` 全链路指标聚合、Provider Token `usage` 解析与 CLI `/stats` 实时面板/退出汇总
- [x] Phase 1G 实机延迟与闭环稳定性优化：验证帧同步（先等重绘/刷新最新帧再发工具输出）、`thinking` 可配关闭、块级历史裁剪保 KV Prefix Cache、PowerShell UTF-8 输出与精简提示词、高危确认期自动 disarm 急停
- **验收标准**：能用文字或语音完成 3 个跨应用实测任务（例如「打开记事本写一段内容并保存到桌面」、「打开浏览器搜索指定内容」），全程可随时晃动鼠标 20ms 内打断。

### Phase 2：精准操控质变 —— L1/L2 混合定位 + 安全门控（4~5 天）
- [x] `dive-windows`：升级 UIA `IUIAutomationCacheRequest` 批量缓存 + 语义/模糊/空间混合打分器（已实现原生窗口枚举/激活 `WindowManager` 与 `match_uia_control` 多维打分）
- [x] `dive-providers`：实现 `OpenAiCompatGrounding` 接入阿里云百炼 `gui-plus`（及 `qwen3-vl-plus` 备选），完成 `[0, 1000]` 归一化坐标到多屏物理像素的精确换算（`OpenAiCompatGroundingProvider` 已落地并接入引擎 L2 流程）
- [x] `dive-capture`：实现帧差检测 + Smart FPS（动作后 `+250ms/+700ms/+1400ms` 自动补推验证帧）（`FrameThumbnail` / `SmartFpsScheduler` / `HighResFrameCache` 已完成并接入 Windows 抓屏回调与引擎验证帧等待）
- [x] `dive-safety`：实现 L0/L1/L2 风险分级与高危操作暂停确认机制（新增上下文感知 `classify_tool_action_with_context` 与隐私窗口 `PrivacyFilter`，已接入引擎门控与推帧暂停）
- **验收标准**：在原生 Win32/Edge/VS Code（L1 UIA 命中）及自绘界面/微信/网页 Canvas（L2 `gui-plus` 兜底）上，10 项常见点击与表单任务首步命中率显著提升；删除/发送/危险命令必触发确认。
- **Phase 2C 验收说明**：已完成全部离线单元测试与 Mock 集成测试（原生窗口管理、L1→L2 混合定位、Grounding Token 计量、上下文确认、隐私窗口暂停推帧/L2 跳过、帧差提前完成验证、Smart FPS 调度与 `invalid_arguments` 连续 action_id 观测）及 Release 构建验证，待主人实机复测验收。

### Phase 3：高自由度形态 —— MCP 扩展 + 多模型 + 纯 Rust 桌面 UI（5~7 天）
- [x] `dive-mcp`：纯 Rust 实现 MCP 2025-03-26 客户端（Stdio + Streamable HTTP/SSE 兼容，不依赖外部 Node/rmcp 运行时）与 Tool Router（置顶工具常驻 + `discover_mcp_tools` 按需激活，已接入实时运行时）
- [x] 多模型与通用 HTTP VLM 通道：已落地 `qwen_omni_realtime` + `openai_compat_vlm` + `openai_compat_grounding`，OpenCode Go `session_header` 会话亲和头，以及桌面 UI 运行时 Provider 热切换（重载 DPAPI 密钥后重连并保留 mode/共享 metrics/telemetry）
- [ ] 第二个 WebSocket Realtime Provider（如智谱 `GLM-Realtime`，按需后续按同一 `RealtimeProvider` Trait 接入）
- [x] `apps/clawerdive`：
  - [x] 系统托盘（`tray-icon` + `muda`，程序化图标 + 中文右键菜单）+ 全局热键（`global-hotkey`，解析/注册失败优雅降级）
  - [x] 纯 Rust `egui`（`eframe` glow）极简悬浮状态胶囊（实时状态、模式切换、一键急停、快捷文字输入框、隐私/高风险确认/回复折叠区，Best-Effort `WDA_EXCLUDEFROMCAPTURE`）与设置面板（三 Tab：Provider/DPAPI Key 管理、MCP Server 状态、运行监控，支持「应用 / 重新连接」热切换）
  - [x] Win32 + Direct2D 96 DPI 全屏透明穿透 Overlay（点击双环涟漪、目标蓝/高危红圆角高亮框，强制 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 失败即销毁窗口；空闲 KillTimer 零刷新）
  - [x] 桌面 UI 与实时引擎全链路总装：专用 runtime 线程 + Tokio，有界通道命令桥接，单一确认源（confirm_id 防陈旧/竞态），EventBus 事件映射，Provider 热切换重载 DPAPI 配置，干净 Shutdown/资源回收
- [x] 接入 Windows DPAPI（`CryptProtectData`/`CryptUnprotectData`）加密持久化 API Key 与 JSON vault 原子替换
- [ ] 主人实机验收：脱离终端默认 `--run-ui` / 独立 `.exe` 常驻空闲内存 < 40MB、真实多 Provider 切换与 MCP 挂载、Overlay/DPI/托盘/热键交互体验实测（离线单测与 Release 构建已覆盖）
- **验收标准**：脱离终端独立运行 `.exe`，常驻空闲内存 < 40MB；支持 UI 内切换模型与挂载外部 MCP Server。

### Phase 4A：GUI 优先多步批执行、任务规划板与优雅续跑（已完成离线总装）
- [x] `desktop_scroll` 补齐 `image_xy` 直传定位，复用 L1/L1.5/同模型跳过冗余 L2 链路
- [x] 新增第 12 个核心工具 `desktop_batch`（1~10 步可见 GUI 键鼠批执行，批内 180ms 滑行 + 120ms 可中断步间延迟，逐步急停/隐私、安全门控、前台漂移熔断、Fail-Fast 与整批统一 1 次验证帧）
- [x] 新增第 13 个核心工具 `task_update_plan` 轻量规划板（1~8 步），通过 `NextRequestOptions.observation_note` 注入紧凑进度，不改静态 System Prompt 保护 KV Cache
- [x] 动态思考与决策轮次预算：`should_enable_initial_thinking` 仅复杂长任务首轮/批熔断/停滞/连续失败/继续执行时一次性 `thinking=enabled`；按 `response_id` 统计决策轮次，剩余 ≤3 轮预警，触顶后发 `disable_tools=true` 收尾总结并发布 `TurnBudgetReached`
- [x] 胶囊桌面 UI 新增「继续执行」按钮与任务进度行、`ContinueTask` 续跑入口，保留任务规划板并清空预算状态；`config.example.toml` 默认示例更新为 `max_tool_rounds = 25`

### Phase 4B：桌面类 DOM UIA、高清局部放大/SoM、App Playbook 与隔离定位子流程（已完成离线总装）
- [x] UIA 类 DOM 接入：`desktop_inspect_ui` 支持 `query` / `region_image_xy` / `include_popups` / `include_focused`，返回可直接点击的截图 `image_xy`、物理 bounds 与焦点控件，双层隐私门控拦截；`localize_with_uia` 升级为 approx 局部区域 `inspect_with_options` 优先、全局关键词 query 穿透回退。
- [x] `desktop_batch` 同进程弹窗防误熔断：同进程无标题菜单/返回已知窗口平滑重基线不熔断；同进程全新命名模态对话框精准熔断并标记 `same_process_dialog=true`；跨进程抢焦立即硬熔断。
- [x] 新增 `desktop_zoom_region`：基于原生高分原始帧局部裁剪 + 2× 放大与 Set-of-Marks `[1][2][3]` 标框，经 `NextRequestOptions.extra_images` 一次性多图附件随下一轮观测发送（不污染静态 system prompt，隐私窗不裁剪不上传）。
- [x] 新增 `playbook.rs` 轻量 GUI 应用秘籍（PowerPoint/Excel/Word），按前台进程通过 `observation_note` 动态注入操作提示，不改系统提示词保护 KV Cache。
- [x] 新增 `desktop_find_and_act` 隔离定位子流程：独立 Provider 连接 + 7 个纯可视化工具白名单 + 精简单点 Prompt + 硬步数上限 5，支持 region_hint 首轮 SoM 放大图、子流程逐步安全门控/高风险确认、180ms 光标滑行、每步写操作刷新验证帧、退出 close 连接，并以精简交付包 + 主流程统一 1 次 Verifying 截图返回。
- [x] System Prompt 升级为 15 个桌面工具与分工原则（主流程高频操作 / inspect_ui 面板焦点 / zoom_region 密集小图标色块 / find_and_act 单点微专家）。

### Phase 4C：UIA 限时修复与 Live PowerPoint COM 实时可视化（已完成离线总装）
- [x] 4C-1：修复 `win32/uia.rs` 无界 `FindAllBuildCache(TreeScope_Subtree)` 在 PowerPoint 等大窗口上的 3 秒阻塞——所有根统一严格限时 `ControlViewWalker` BFS（主窗 80ms / `inspect_with_options` 160ms），新增 `region` 查询空间容器子树剪枝；保留同进程弹窗优先扫描与 focused 控件。
- [x] 4C-1：新增纯 Rust Win32 STA `IDispatch` Live PowerPoint COM Bridge（`PowerPoint.Application`）：`PptBridge` / `Win32PptBridge` / `UnsupportedPptBridge`、`PptSlideSnapshot` 对象树、`PptEditRequest` 声明式批量编辑（背景纯色/渐变、字体双写 Name/NameFarEast、形状更新/新增/删除、ZOrder、撤销项）、BGR OLE 颜色换算、`GetActiveObject` 只读附着与 `CoCreateInstance` 自动启动、单线程 STA 隔离；测试数 dive-windows 111。
- [x] 4C-2：核心工具增至 **17** 个：新增 `ppt_inspect_slide`（L0 只读对象树、双层隐私门控、不等待验证帧）与 `ppt_edit_slide`（L1 实时可视化写、Ask 确认门、dry-run、实时修改后统一 1 次 Verifying 截屏验收并回传最新对象树与验收 hint）；`DesktopToolExecutor` 注入 `PptBridge`（Win32 链式注入 `Win32PptBridge`）。
- [x] 4C-2：升级 PowerPoint Playbook 与 System Prompt 为混合执行策略——具备实时接口的 Microsoft PowerPoint 优先 `ppt_inspect_slide` + `ppt_edit_slide` 实时修改并看图验收（禁止手点渐变色标/几十次属性框/`system_shell` 离线脚本），无专用接口软件继续键鼠可视化 + `desktop_batch` / `desktop_zoom_region` / `desktop_find_and_act`。

### Phase 4：全双工语音打磨与 Guide 模式（后续演进）
- [ ] 集成回声消除（WebRTC AEC）与本地 Silero VAD，实现外放扬声器场景下的自然插话打断
- [ ] 完善长连接自动续传（Session Rollover）与 Token/费用实时统计面板
- [ ] 基于已有 Direct2D Overlay 扩展 **Guide 模式**（只画箭头、红框与步骤气泡指导用户，不接管键鼠）
- [ ] 敏感窗口黑名单与自动暂停推流
- [ ] 打包发布（GitHub Release 独立 `.exe` + 便携 zip）

---

## 9. 已知风险与缓解策略

| 风险 | 表现 | 缓解策略 |
| :--- | :--- | :--- |
| **百炼 Realtime WebSocket 协议细节变动** | 字段名或音频格式/VAD 参数随模型新版本微调 | 在 `dive-providers` 增加原始事件 JSON 录制与回放调试开关（脱敏后），所有字段反序列化容错 |
| **高分屏多显示器坐标错位** | 副屏 100% + 主屏 150% 时点偏 | 统一 Per-Monitor V2 DPI + 单元测试覆盖负坐标/混合缩放换算 + 按目标显示器局部截取 |
| **Windows 程序化 WGC 抓屏被权限策略拒绝** | Windows 11 24H2+/26H2 对未打包应用调用 `CreateForMonitor` 返回 `E_ACCESSDENIED`，WGC 不可用 | `dive-capture` 采用「WGC 优先 + 同一 `windows-capture` crate 的 DXGI Desktop Duplication 自动回退」；日志与基准明确打印实际后端及回退原因；DXGI 静止屏超时复用缓存帧并区分新帧/复用帧 |
| **管理员窗口点不动（UIPI）** | 任务管理器或提权终端无法响应 `SendInput` | 检测目标窗口完整性级别，返回 `ElevationRequired` 明确提示，支持可选管理员启动模式 |
| **外放声音触发 AI 自我打断** | AI 播报语音被麦克风回录进 Realtime 流 | Phase 1 支持耳机模式或“播报时半双工静音/按键说话”；Phase 4 引入 WebRTC AEC 彻底解决 |
| **MCP 工具过多导致实时流变慢** | 挂载几十个工具后模型响应延迟增大 | 强制通过 Tool Router 限制常驻注册工具数，其余工具通过 `discover_mcp_tools` 按需挂载 |
| **长会话费用消耗快** | 持续高频推桌面视频帧导致费用升高 | Smart FPS 静止降频 + 空闲自动休眠暂停推流 + 悬浮条实时显示当前会话推帧/Token 估算 |
