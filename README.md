<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="src/brand/wordmark-dark.svg">
  <img src="src/brand/wordmark.svg" width="320" alt="LDive — Landdive">
</picture>

### Landdive (`LDive`) — Windows 原生多 LLM 视觉桌面 Agent 与点击穿透透明标注客户端

**摆脱单一闭源生态绑定 · 单一 Rust 原生 EXE · 深度适配微软 Windows 10 / 11**

[![Version](https://img.shields.io/badge/Version-v0.17.0-0EA5E9?style=flat-square)](CHANGELOG.md)
[![Release](https://img.shields.io/github/v/release/JonePoon/landdive?color=0284C7&style=flat-square)](https://github.com/JonePoon/landdive/releases/latest)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?style=flat-square&logo=windows)](https://github.com/JonePoon/landdive/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-Edition%202024-F97316?style=flat-square&logo=rust)](Cargo.toml)
[![Multi-LLM](https://img.shields.io/badge/Models-OpenAI%20%7C%20Claude%20%7C%20Gemini%20%7C%20Qwen%20%7C%20Doubao%20%7C%20Kimi%20%7C%20Ollama-10B981?style=flat-square)](docs/providers.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-3B82F6?style=flat-square)](LICENSE)

[**下载最新 Windows 版**](https://github.com/JonePoon/landdive/releases/latest) · [**大模型接入指南**](docs/providers.md) · [**Windows 适配与安全指南**](docs/windows-guide.md) · [**系统架构设计**](docs/architecture.md) · [**变更日志**](CHANGELOG.md)

</div>

<br>

<div align="center">
  <img src="docs/assets/demo-hero-windows.gif" width="880" alt="Landdive (LDive) Windows 多 LLM 端到端演示：DXGI 截屏 + Win32 UIA 控件感知 + Unicode 中文输入 + 点击穿透透明画布标注">
  <br>
  <sub><strong>实时视觉闭环演示</strong>：任意多模态大模型观看 Windows 桌面 + Win32 UI Automation 控件树 → 稳定写入中文 → 在点击穿透透明画布上实时画框、画箭头与文字卡片。</sub>
</div>

---

## 为什么选择 Landdive (LDive)？

社区里有两个同名的 Freefall 项目，但各有局限：

| 特性对比 | 原版 `colonelpanic8/freefall` | `walidboulanouar/freefall` | **本项目 `Landdive (LDive)` (v0.17.0)** |
|---|---|---|---|
| **支持的大模型** | 仅限 OpenAI Skydive（需 ChatGPT 账号） | 多模型（OpenAI / Claude / Gemini / Ollama 等） | **全模型原生支持（15 个一键预设 + 三协议原生 Tool Calling & 全协议 SSE 流式）+ 自动重试与费用熔断** |
| **Windows GUI 悬浮条** | 原生 Rust 透明悬浮条 | 仅 macOS 有 Swift App，Windows 为无头 CLI 预览 | **全中文原生透明悬浮条 + Visual Skills 技能库 + `Alt+Shift+Space` 全局呼出 + DPAPI 加密 + 托盘/开机自启** |
| **Windows 点击穿透画布** | Win32 `WS_EX_LAYERED \| WS_EX_TRANSPARENT` | Windows 暂不支持屏幕画笔 | **完整保留并适配任意多模态大模型画框 / 画圈 / 箭头 / 中文卡片 + 可配 TTL 自动淡出** |
| **Windows UIA 控件感知** | 无 | 有（未实机验收） | **原生 `IUIAutomation` 前台控件提取 + 严格密码框屏蔽 + UIPI 提权探测** |
| **运行依赖与分发** | 单 EXE（需伴生 `freefall-rtc.exe`） | 需捆绑 Python 运行时 + 本地 WebSocket Brain | **单一瘦身纯 Rust `landdive.exe` + 商业 Inno Setup 安装包与 SHA-256 自更新** |
| **安全治理与开放协议** | 基础确认弹窗 | Drive / Guide / Dry-run + 风险拦截 | **三模式快切 + 企业 `policy.toml` 策略锁与 `audit.jsonl` 审计 + 13 工具 MCP Server + 全局双按 `Esc` 急停** |

---

## 交互演示

<table>
  <tr>
    <td align="center" width="50%">
      <img src="docs/assets/demo-providers-ui.gif" alt="Landdive Windows 设置面板一键切换多大模型厂商预设并测试连通性">
      <br>
      <sub><strong>15 大厂商预设一键切换 &amp; 真实视觉连通测试</strong> — 悬浮条内置 <code>模型配置</code> 设置页，API Key 通过 Windows DPAPI 加密保存至 <code>%APPDATA%\landdive\config.toml</code>。</sub>
    </td>
    <td align="center" width="50%">
      <img src="docs/assets/demo-modes-safety.gif" alt="Guide、Dry-run、Drive 三种安全控制模式与全局双 Esc 急停演示">
      <br>
      <sub><strong>三种运行模式 &amp; 双重安全防护</strong> — <code>Guide</code> 硬拦截所有点击输入，<code>Dry-run</code> 仅画橙色预览，<code>Drive</code> 自动拦截删除/支付等高危指令并支持任意窗口双按 <code>Esc</code> 急停。</sub>
    </td>
  </tr>
</table>

---

## 四级分拆提准架构（小模型也能 95%+ 精准操控）

普通多模态模型操作桌面失败，大多是因为把“拆解步骤 + 猜像素坐标 + 记快捷键”全压在一次推理里。Landdive v0.17.0 采用**四级分拆协同**：

1. **Level 1 · 零模型瞬间命令（1ms / 0 费用）**：对“打开记事本/设置/下载/QQ/微信”“向下滚”“复制/粘贴/保存/切窗口/截图”“清空画布”等高频单一指令本地 1ms 直达，不发截图、不花 Token；复合多步骤指令自动交回大模型。
2. **Level 2 · Win32 UIA `#N` 控件编号直点（0ms 定位）**：前台 UIA 控件树自动编号，模型直接返回 `click_element(#3)` / `type_element(#5, "文本")` 命中精确物理像素中心，无需硬猜坐标，且严格跳过密码框及其子树。
3. **Level 3 · Planner + Grounder 双模型分拆（可选）**：强推理主模型（Claude / GPT / Qwen-Max 等）专注规划并输出 `point("右上角设置齿轮")`，由本地 UIA 匹配或轻量视觉定位器（如本地 Ollama `qwen2.5vl:7b`，支持 `[0, 1000]` 归一化坐标）专精找坐标点击。
4. **Level 4 · 免费双向语音闭环**：内置 **Windows 原生离线免费语音识别（STT → LLM）** 与 5 组一键语音预设（含免费本地 `whisper.cpp`、硅基流动 `SenseVoice`、Groq `Whisper`），配合免费 **Windows SAPI 中文语音播报（支持一键试听）**。

```mermaid
flowchart LR
    U[用户指令<br/>全中文悬浮条 / CLI / 免费语音 STT] --> INST{Level 1: 瞬间命令?<br/>src/llm/instant.rs}
    INST -->|高频直达 1ms / 0 Token| G{安全门控 & 模式策略<br/>src/llm/safety.rs}
    INST -->|复杂视觉任务| A[Multi-LLM Planner 闭环<br/>src/llm/agent.rs]
    C[DXGI / GDI 物理帧捕获<br/>Per-Monitor DPI v2] --> A
    UIA[Win32 UI Automation<br/>#N 控件树 · 屏蔽密码框] --> A
    A --> P{多协议视觉模型<br/>OpenAI兼容 / Claude / Gemini}
    P -->|click_element #N| UIARES[Level 2: UIA 物理中心直点]
    P -->|point 目标描述| GRD[Level 3: UIA匹配 / Grounder定位小模型]
    P -->|常规像素/画笔| R[容错解析 & 坐标缩放]
    UIARES & GRD & R --> G
    G -->|Guide / Dry-run| INK[Win32 点击穿透透明画布<br/>+ 免费 SAPI 中文语音播报]
    G -->|Drive 高危| CFM[人工确认横幅<br/>自动唤出 · 允许 / 拒绝]
    CFM -->|允许| EXEC[Win32 执行器<br/>UIPI检测 / 无痕粘贴 / ShellExecuteW]
    G -->|Drive 常规| EXEC
    ESC[WH_KEYBOARD_LL 全局钩子<br/>任意窗口连按两次 Esc] -.->|立即中止并释放按键| A
```

更多底层设计细节请参阅 [docs/architecture.md](docs/architecture.md)。

---

## 支持的大模型厂商与一键预设

在悬浮条 **设置 → 模型配置** 中点击预设按钮，或命令行传入 `--llm-preset <ID>` 即可一键切换（共 **15 个内置预设**）：

| 预设 ID | 厂商名称 | 协议类型 | 默认 Base URL | 默认视觉模型 | 默认环境变量 | 密钥要求 |
|---|---|---|---|---|---|---|
| `landdive-cloud` | Landdive 云托管 (自动路由) | OpenAI 兼容 | `https://api.landdive.ai/v1` | `landdive-auto` | `LANDDIVE_CLOUD_TOKEN` | 需要 |
| `openai` | OpenAI | OpenAI 兼容 | `https://api.openai.com/v1` | `gpt-4o` | `OPENAI_API_KEY` | 需要 |
| `anthropic` | Anthropic Claude | Anthropic 原生 | `https://api.anthropic.com` | `claude-sonnet-4-20250514` | `ANTHROPIC_API_KEY` | 需要 |
| `gemini` | Google Gemini | Gemini 原生 | `https://generativelanguage.googleapis.com` | `gemini-2.5-flash` | `GEMINI_API_KEY` | 需要 |
| `gemini-live` | Gemini Live 实时流 (免费层) | Gemini Live WebSocket | `https://generativelanguage.googleapis.com` | `gemini-live-2.5-flash-preview` | `GEMINI_API_KEY` | 需要 |
| `qwen` | 通义千问 (DashScope) | OpenAI 兼容 | `https://dashscope.aliyuncs.com/compatible-mode/v1` | `qwen-vl-max` | `DASHSCOPE_API_KEY` | 需要 |
| `doubao` | 豆包视觉 (火山方舟) | OpenAI 兼容 | `https://ark.cn-beijing.volces.com/api/v3` | `doubao-1-5-vision-pro-32k-250115` | `ARK_API_KEY` | 需要 |
| `kimi` | Kimi 视觉 (Moonshot) | OpenAI 兼容 | `https://api.moonshot.cn/v1` | `moonshot-v1-8k-vision-preview` | `MOONSHOT_API_KEY` | 需要 |
| `glm` | 智谱 GLM | OpenAI 兼容 | `https://open.bigmodel.cn/api/paas/v4` | `glm-4v-plus` | `ZHIPU_API_KEY` | 需要 |
| `siliconflow` | 硅基流动 (SiliconFlow) | OpenAI 兼容 | `https://api.siliconflow.cn/v1` | `Qwen/Qwen2.5-VL-72B-Instruct` | `SILICONFLOW_API_KEY` | 需要 |
| `deepseek` | DeepSeek VL (经硅基流动视觉) | OpenAI 兼容 | `https://api.siliconflow.cn/v1` | `deepseek-ai/deepseek-vl2` | `SILICONFLOW_API_KEY` | 需要 |
| `openrouter` | OpenRouter | OpenAI 兼容 | `https://openrouter.ai/api/v1` | `anthropic/claude-sonnet-4` | `OPENROUTER_API_KEY` | 需要 |
| `ollama` | Ollama (本地) | OpenAI 兼容 | `http://127.0.0.1:11434/v1` | `qwen2.5vl:7b` | *(无)* | **免 Key** |
| `lmstudio` | LM Studio (本地) | OpenAI 兼容 | `http://127.0.0.1:1234/v1` | `qwen2.5-vl-7b-instruct` | *(无)* | **免 Key** |
| `custom` | 自定义 OpenAI 兼容 | OpenAI 兼容 | `http://127.0.0.1:8000/v1` | `gpt-4o-mini` | `LANDDIVE_LLM_API_KEY` | 视地址而定 |

> [!TIP]
> 凡是指向本机回环地址（`127.0.0.1`、`localhost`、`::1`）的接口均自动放行免 API Key 检查；所有 API Key 写入 `config.toml` 时自动通过 Windows DPAPI 加密为 `dpapi:...` 密文，且日志、崩溃报告、错误提示与 `--probe` 输出都会自动将 API Key、`Bearer ...`、`sk-...`、`AIza...` 脱敏为 `[REDACTED]`。详细配置请参阅 [docs/providers.md](docs/providers.md)。

---

## 快速开始

### 1. 下载安装（推荐）

从 [**GitHub Releases**](https://github.com/JonePoon/landdive/releases/latest) 获取 Windows x64 发行版（全部附带 `SHA256SUMS` 校验清单）：

- **标准安装包（推荐，支持开机自启与一键静默自更新）**：下载 `Landdive-0.17.0-x86_64-setup.exe` 双击完成向导安装（默认当前用户目录，无需管理员提权）。
- **便携免安装版**：下载 `Landdive-v0.17.0-windows-x86_64.zip`，解压后直接**双击 `landdive.exe`** 启动桌面透明悬浮条（无黑框控制台，零 Python 依赖）。

首次启动后：

1. 未配置密钥时悬浮条会自动展开全中文新手引导卡片，点选 **「配置第三方模型 / API Key」** 或 **「本地免费 Ollama 离线启动」**。
2. 在 **设置 → 模型配置** 点选任意厂商预设（例如 **通义千问**、**豆包视觉**、**Kimi 视觉**、**Claude**、**Gemini** 或本地 **Ollama**）。
3. 按 `Ctrl+V` 或点击输入框旁 **「粘贴」** 填入 API Key（本地 Ollama / LM Studio 免密），点击 **测试连接**（真实 `64×64` 多模态视觉探测）确认绿灯连通。
4. 在输入框输入指令（如 `打开记事本写一段会议纪要，并圈出保存按钮`）回车即可；或点击 **语音** 使用免费 Windows 原生离线语音识别。

### 2. 离线体验透明穿透画布（无需任何 API Key）

```powershell
.\landdive.exe --mode windows --demo
```

### 3. 命令行与自动化调用

```powershell
# 使用通义千问视觉模型直接执行 Windows 桌面任务
$env:DASHSCOPE_API_KEY = "your-dashscope-key"
.\landdive.exe --llm-preset qwen --prompt "打开计算器并计算 128 * 36"

# 使用火山方舟豆包视觉或 Moonshot Kimi 视觉模型
$env:ARK_API_KEY = "your-ark-key"
.\landdive.exe --llm-preset doubao --prompt "整理当前屏幕里的待办项"

# 使用本地 Ollama（完全离线、无需 Key）进入 Guide 模式：仅在屏幕画箭头标注，禁止点击
.\landdive.exe --provider ollama --llm-model qwen2.5vl:7b --agent-mode guide --prompt "圈出当前窗口里的设置入口"

# 使用 Anthropic Claude 进入 Dry-run 演练模式：以橙色圆圈预览将要点击的位置
$env:ANTHROPIC_API_KEY = "your-anthropic-key"
.\landdive.exe --llm-preset anthropic --agent-mode dry-run --prompt "帮我清理浏览器缓存"

# 检查并安装最新版本（SHA-256 校验 + Inno Setup 静默热更新）
.\landdive.exe --check-update
.\landdive.exe --update

# 环境与大模型配置诊断（自动脱敏密钥）
.\landdive.exe --probe
```

### 4. MCP Server 接入（Claude Code / Codex / Cursor）

Landdive 内置生产级 **MCP（Model Context Protocol）JSON-RPC 2.0 over stdio** 服务器（`landdive --mcp` 或 `landdive mcp`），可让 Claude Code、Codex、Cursor 等外部 AI Agent 安全调用本机桌面观察、点击输入、应用启动与透明画布标注，同时强制继承密码框涂黑、敏感密码管理器截屏拦截、高危快捷键/Shell 命令拦截与 Windows UIPI 保护：

```json
{
  "mcpServers": {
    "landdive": {
      "command": "C:\\Program Files\\Landdive\\landdive.exe",
      "args": ["--mcp"]
    }
  }
}
```

> 暴露 13 个工具：8 个桌面标准工具 `desktop_observe`（截屏 + UIA `#N` 控件树，自动涂黑密码区并拦截密码管理器）、`desktop_click`、`desktop_type`、`desktop_hotkey`、`desktop_open`、`desktop_ink_annotate`、`desktop_ink_clear`、`desktop_list_skills`（查询内置与自定义 Visual Skills 桌面 SOP 清单），以及 5 个多机器人工程团队工具 `crew_start`、`crew_status`、`crew_steer`、`crew_control`、`crew_skills`。全部工具受企业 `policy.toml` 策略管控（支持彻底禁用 MCP 或按只读模式拦截写操作）并输出脱敏结构化审计日志至 `audit.jsonl`；所有诊断日志仅输出到 `stderr`，保证 `stdout` 协议流纯净。

### 4.1 多机器人工程团队（Crew）

Landdive 内置 6 机器人工程 Crew（规划/开发/审查/验收/治理/调研）与本地 poteto（pstack）、mstack、治理技能库协同：外部 Agent 可通过 MCP 工具 `crew_start` / `crew_status` / `crew_steer` / `crew_control` / `crew_skills` 启动多机器人任务、实时插话纠偏与暂停/恢复/急停；本地用户可直接使用 `landdive crew` 进入实时交互控制台、`landdive crew run <目标>` 直接派活、`landdive crew skills` 离线浏览技能（无需 LLM API Key）。完整架构、验收铁律、MCP 示例与实时命令表见 [docs/crew.md](docs/crew.md)。

---

## Windows 专属原生适配亮点

- **内嵌 `PerMonitorV2` Manifest 与多屏物理像素捕获**：编译期将 `packaging/landdive.manifest`（`asInvoker`、Windows 10/11 `supportedOS`、`dpiAwareness=PerMonitorV2`、`longPathAware`）直接嵌入 `landdive.exe`，支持单屏、指定屏与 `--monitors all` 负坐标混合缩放多屏拼接。
- **Windows DPAPI 静态密钥加密与全链路脱敏**：API Key 落盘自动调用 Win32 `CryptProtectData`（当前用户作用域）加密为 `dpapi:...` 存储，支持从旧 `%APPDATA%\freefall\config.toml` 无缝迁移；运行日志与崩溃报告强制脱敏。
- **Win32 点击穿透透明画布 (`LanddiveOverlayWindow`)**：采用 `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST` + 纯 Rust `tiny-skia` & `cosmic-text`，自动发现微软雅黑等中文字体，画笔悬浮于任意窗口上方且不阻挡鼠标点击。
- **微软 `IUIAutomation` 前台控件感知 + UIPI 提权探测**：每轮自动提取前台窗口可见交互控件及精确像素中心点；遇到 `IsPassword = true` 密码框直接跳过整棵子树；操控提权窗口前自动识别 UIPI 限制并提示人工接管。
- **无痕剪贴板中文输入 + Unicode 降级**：长中文/多行文本优先通过无痕剪贴板粘贴（写入 `ExcludeClipboardContentFromMonitorProcessing` 与 `CanIncludeInClipboardHistory = 0` 规避污染 `Win+V` 历史并在 60ms 后恢复原剪贴板），失败自动回退 `SendInput` `KEYEVENTF_UNICODE`。
- **`ShellExecuteW` 安全直达（`computer.open`）**：原生识别中英文常见应用与开始菜单 `.lnk` 快捷方式，采用严格 URI 白名单（仅 `http:`/`https:`/`ms-settings:`）并拦截 `.bat`/`.ps1`/`.vbs`/`.msi`/`.lnk`/`.msix` 等高危脚本与包文件。
- **全局 `WH_KEYBOARD_LL` 双按 `Esc` 急停**：独立线程监听真实键盘事件，任意窗口下 750ms 内连按两次 `Esc` 立即停止 Agent 循环、释放全部按住的修饰键并清空画布。
- **Visual Skills 桌面技能库与企业治理 (`policy.toml` / `audit.jsonl`)**：内置 6 个精选 Windows 桌面 SOP 技能并支持将历史任务一键沉淀为自定义技能与 Ed25519 离线签名认证；企业管理员可通过 `%ProgramData%\Landdive\policy.toml`（或 `LANDDIVE_POLICY_PATH`）下发模型域名白名单、强制高危人工确认、锁定只读模式、追加敏感进程黑名单、禁用 MCP 通道并开启自动轮转的脱敏审计日志 `audit.jsonl`。
- **全局快捷键呼出与标注自动淡出**：支持 Windows 全局快捷键 `Alt+Shift+Space` 随时唤出并聚焦控制栏，点击穿透画布支持按秒自动淡出（`ink_ttl_secs`）。
- **SHA-256 校验自更新**：自动检测 GitHub Releases（支持 `LANDDIVE_NO_AUTO_UPDATE` / `LANDDIVE_UPDATE_URL` 环境变量及旧 `FREEFALL_*` 回退），校验 `SHA256SUMS` / `SHA256SUMS.txt` 并预留 `SHA256SUMS.minisig` 离线签名钩子。

详细 Windows 权限、UAC 提权注意事项与别名表请参阅 [docs/windows-guide.md](docs/windows-guide.md)。

---

## 配置文件与常用参数

所有在悬浮条所做的修改均原子保存至 `%APPDATA%\landdive\config.toml`（API Key 自动 DPAPI 加密，CLI 参数仅覆盖单次运行）：

```toml
schema_version = 2
bar_theme = "dark"
monitors = "primary"
overlay = true
ink_ttl_secs = 0
global_hotkey = true
close_to_tray = false
keep_on_top = true
launch_at_startup = false

[llm]
provider = "openai-compatible"
preset = "qwen"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen-vl-max"
api_key = ""
api_key_env = "DASHSCOPE_API_KEY"
agent_mode = "drive"        # drive | guide | dry-run
uia_enabled = true          # 启用 Win32 UI Automation 控件感知与 #N 编号直点
instant_commands = true     # 启用 1ms 零模型瞬间命令直达
max_steps = 25              # 单次任务默认最大循环步数 (0 = 不限, 推荐 25)
max_budget_usd = 0.50       # 可选：单次任务预估费用上限（USD），超额自动熔断
step_delay_ms = 450         # 执行后等待 UI 刷新毫秒数
temperature = 0.1
max_image_width = 1280      # 截图发给 LLM 前的最大等比缩放宽度
confirm_dangerous = true    # 高危操作自动唤出人工确认横幅
system_prompt = ""

[llm.grounder]
enabled = false             # 可选：启用双模型定位器（用轻量视觉模型专精找坐标）
provider = "openai-compatible"
preset = "ollama"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
api_key = ""
api_key_env = ""

[stt]
enabled = true
backend = "windows-native"  # windows-native (免费离线) | openai-compatible
preset = "windows-native"   # windows-native | whisper-local | siliconflow | groq | openai
base_url = "https://api.openai.com/v1"
model = "whisper-1"
api_key = ""
api_key_env = "OPENAI_API_KEY"
language = "zh"
```

<details>
<summary><strong>展开查看完整 CLI 参数与快捷键速查</strong></summary>

| 参数 | 说明 |
|---|---|
| `--provider <PROVIDER>` | 协议或厂商别名：`openai-compatible`、`anthropic`、`gemini`、`gemini-live`、`qwen`、`doubao`、`kimi`、`claude`、`ollama`、`openrouter` 等 |
| `--llm-preset <PRESET>` | 应用 15 个内置厂商预设之一（如 `landdive-cloud`、`openai`、`anthropic`、`gemini`、`qwen`、`doubao`、`kimi`、`ollama` 等） |
| `--game-mode` | 开启游戏 / 低延迟实时模式（跳 UIA、双帧对比、坐标网格、1–8 步连招、免误弹窗） |
| `--coordinate-grid` | 叠加零模型 100px 像素坐标网格与刻度 |
| `--stream-fps <FPS>` | Gemini Live 实时屏幕共享推流帧率（0.2–5.0） |
| `--frame-diff <RATIO>` | 零模型本地画面变化阈值（0.0–0.5，0 = 关闭静止跳过） |
| `--llm-base-url <URL>` | 覆盖模型 API Base URL |
| `--llm-model <MODEL>` | 覆盖多模态模型名称 |
| `--llm-api-key <KEY>` | 临时指定 API Key（建议优先用环境变量或设置页 DPAPI 加密保存） |
| `--llm-api-key-env <ENV>` | 指定 API Key 读取的环境变量名 |
| `--agent-mode <drive\|guide\|dry-run>` | 指定运行安全模式 |
| `--no-uia` | 关闭 Windows UI Automation 控件树感知与 `#N` 编号直点 |
| `--no-instant` | 关闭 1ms 零模型瞬间命令路由 |
| `--grounder-base-url` / `--grounder-model` / `--grounder-api-key` | 启用并覆盖双模型视觉定位器（Grounder）配置 |
| `--max-steps <N>` | 单次任务最大步数（默认 `25`） |
| `--no-confirm-dangerous` | 关闭高危操作弹窗确认（慎用） |
| `--stt-backend <windows-native\|openai-compatible>` / `--stt-preset <ID>` | 选择免费 Windows 原生离线 STT 或云端/本地 Whisper 预设 |
| `--stt-base-url` / `--stt-model` / `--stt-api-key` / `--stt-language` | 覆盖语音转文字（STT）接口配置 |
| `--bar` / `--prompt` / `--interactive` / `--mcp` | 启动悬浮条 / 单次任务 / 终端多轮交互 / MCP stdio 服务器（支持 `landdive mcp` 子命令别名） |
| `--monitors <primary\|all\|INDEX\|NAME>` | 选择主屏、全部显示器或指定显示器 |
| `--check-update` / `--update` / `--no-auto-update` | 检查更新 / 下载校验并静默安装 / 禁用后台更新检查 |
| `--probe` / `--doctor` | 环境与模型诊断报告（零密钥泄漏） |
| `--demo` | 离线点击穿透画布演示 |

**快捷键**：
- **`Alt+Shift+Space`**：全局呼出并聚焦 Landdive 悬浮控制条（可在设置→常规中开关）
- **`Esc` 连按两次**：全局紧急停止、释放全部按住按键、清空透明画布
- **确认横幅弹出时**：`Alt+A`（或非输入态 `Y`）允许，`Alt+D`（或非输入态 `N`）拒绝
- **悬浮条输入框 `Enter`**：自动连接并执行任务

</details>

---

## 从源码编译与打包（Windows）

需要 **Rust 1.85+**（`edition = "2024"`、`x86_64-pc-windows-msvc`）与 **Visual Studio C++ Build Tools**。默认构建主程序 `landdive.exe` **无需 NASM / CMake / OpenH264 / Opus**：

```powershell
# 建议将编译目录指向短英文路径，规避 Windows 260 字符路径限制
$env:CARGO_TARGET_DIR = "$env:TEMP\landdive-target"

# 1. 编译标准极限瘦身 Release 版主程序（默认不含离线 ONNX 唤醒词，体积大幅缩减）
cargo build --release --bin landdive

# 1b. 可选：编译含本地离线 Zipformer ONNX 唤醒词的完整版
cargo build --release --features wake-word --bin landdive

# 2. 运行全部单元测试、契约测试与属性不变量测试
$env:NO_PROXY = "127.0.0.1,localhost"
cargo test --lib
cargo test --bin landdive
cargo test --test governance_contracts
cargo test --test property_invariants

# 3. 严格静态检查
cargo clippy --bin landdive --lib --tests -- -D warnings

# 4. 可选：使用 Inno Setup 6 编译 Windows 安装包（产出 dist\Landdive-0.17.0-x86_64-setup.exe）
iscc /DAppVersion=0.17.0 /DNumericVersion=0.17.0.0 /DBinDir=..\..\target\release /DOutputDir=..\..\dist packaging\windows\landdive.iss

# 5. 重新生成 README 演示动画 GIF（需 Python 3.11+ 与 Pillow）
python scripts\generate-demos.py
```

如需同时编译可选的 WebRTC 辅助进程 `freefall-rtc.exe`，安装 CMake 与 NASM 并先运行 `scripts\prepare-deps.ps1`：

```powershell
cargo build --release --features skydive-rtc --bin landdive --bin freefall-rtc
```

---

## 致谢、许可证与第三方合规声明

本项目基于 MIT 许可证开源（见 [LICENSE](LICENSE)），完整第三方开源组件许可归属与声明请参阅 [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt)。本项目在以下优秀开源项目的基础上完成面向 Windows 商业桌面化与多 LLM 的深度演进：

- 原生 Rust Windows 客户端、悬浮控制条、DXGI 捕获与 Win32 透明穿透画布底座源自 [`colonelpanic8/freefall`](https://github.com/colonelpanic8/freefall)（MIT，Copyright (c) 2026 Ivan Malison）
- 多模型适配理念、Drive/Guide/Dry-run 分级安全模式与 Windows UI Automation 控件感知设计参考自 [`walidboulanouar/freefall`](https://github.com/walidboulanouar/freefall)（MIT）
