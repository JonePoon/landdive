# 变更日志 (Changelog)

## v0.17.0 (2026-12-25) — 对标 Freefall 上游工程加固（安全护栏 / 代理闭环 / 输入与协议对齐）、全多 LLM 跨会话任务记忆与三协议推理/加速升级

### Freefall 上游安全与代理闭环移植（独立重写，零上游代码搬运）
- **Shell 混淆归一与开关级拦截 (`src/llm/safety.rs`)**：新增 `normalize_windows_shell`，把 unicode 破折号、`^`/反引号转义、引号拼接、`%COMSPEC%`/`$env:ComSpec` 展开统一还原后再匹配；新增 `match_shell_exec_switches` 识别 `powershell`/`pwsh` 的 `-e/-ec/-en/-enc/-encodedcommand` 缩写与 `cmd /e:on /c`、`cmd /d /s /k` 等开关组合，`powershell -w hidden -enc`、`pwsh -enc`、`po^wershell`、引号/反引号拼接与明文 `powershell -enc` 同级拦截，正常 `-ExecutionPolicy Bypass`、`Get-Date`、`cmd /e:on ver` 不误伤。
- **个人数据交接过确认 (`src/llm/safety.rs`)**：新增 `match_personal_data_handover`，`share/upload/allow access/sync/connect/send my` 等动作词与 `contacts/location/photos/files/documents/personal info/phone numbers/email addresses/calendar/health data`（含中文「通讯录/联系人/位置/照片/个人资料/手机号/邮箱地址/日历/健康数据」）共现时触发确认；`csv/ics/pdf/icloud/account/local disk` 等本地或结构化反例不误报。
- **未闭合 ` thinking` 不再执行草稿 (`src/llm/prompt.rs`)**：新增 `has_unclosed_think`，`parse_agent_turn` 对未闭合 think 直接拒绝并把反馈交给模型重规划；`strip_think_tags` 不再从思考块里「捞出」第一个 `{` 之后的草稿 JSON 执行，闭合 think 后的合法指令照常解析。
- **Drive 模式回车发送确认 (`src/llm/safety.rs`, `src/llm/agent.rs`, `src/backend/win_uia.rs`)**：UIA 元素新增 `focused`/`multiline`（多行 Edit 判定 48px 高），聚焦单行 Edit/ComboBox 时回车/换行文本/Enter 热键注入 **amber 普通确认**（`high_risk=false`）；多行文档编辑器普通回车豁免换行不弹窗，Ctrl+Enter 仍确认。
- **动作签名重复护栏与连续拒绝早停 (`src/llm/agent.rs`)**：新增 `ActionLoopGuard`（与画面 `frame_delta` 无关，坐标 ±像素容差去重）：同一动作批连续 6 次、同一 `computer.open` 目标连续 4 次即拦截并提示；连续 3 轮动作全部被拒/失败自动终止并记录原因。
- **无回执发送保护 (`src/llm/agent.rs`)**：执行回执超时视为「可能已发送」，新增 `NoAckTracker`，下一次发送类命令（Enter、含换行文本、带发送语义的点击/热键）自动插入 `high_risk=false` 的重新确认横幅。
- **MCP 直连加闸与超时 (`src/mcp.rs`)**：无任务上下文的 `desktop_click` 必须携带非空 `reason` 或 UIA 元素目标，否则返回需确认错误且不打开后端；所有 MCP 工具套 `tokio::time::timeout`（observe 10s / 其它 15s），超时返回 `isError` 结构化错误而非挂死；`desktop_observe` 等超时审计记录为拒绝。
- **整字素键入与空闲轮询重叠 (`src/backend/windows.rs`, `src/backend/mod.rs`)**：`utf16_char_batches` 改用 `unicode-segmentation` 字素簇切分、每批 ≤20 UTF-16 单元（ZWJ 家庭 emoji、组合音标、国旗不拆断）；`Backend` 以 `sleep_burst_start` 锚点计算已等待时长，连续 `computer.sleep`/`wait` 批重叠不叠加，非 sleep 指令、`reset()` 或按住输入（新增 `has_holds()`）清零基线。
- **设备平台上下文对齐 (`src/protocol.rs`)**：Windows 模式 `computer.platform` 由 `"macos"` 更正为 `"windows"` 并下发 `keyboard.keys=[f1..f12]`，上下文写明「this device is Windows, not a Mac」，非 Windows 设备保持原描述。
- **验证门禁**：新增回归测试覆盖上述全部向量；`cargo test --lib`、`--bin landdive`、`tests/governance_contracts.rs`、`tests/property_invariants.rs` 与 `cargo clippy --bin landdive --lib --tests -- -D warnings` 全绿。版本号升至 `0.17.0`（Cargo.toml / Cargo.lock / README 徽章与下载文件名同步）。

### 截屏 10s 卡顿容错、实时陈旧帧防护与 Skydive 403 修复 (`src/session.rs`, `src/llm/stream.rs`, `src/llm/agent.rs`, `src/llm/live.rs`, `src/auth.rs`)
- **中途截屏 10s 指数退避容错**：`Session::frames()` 区分首帧失败（3 次即断）与中途截屏卡顿，失败时立即清空新鲜帧交付标记以阻塞误操作输入，按 `150ms → 1s` 指数退避并同时监听 `display_changed()`，在 `10s` 宽限期内自动恢复并上报状态日志。
- **实时视觉陈旧帧硬拦截**：为 `LiveFrameBuffer` 新增 `invalidate`、`latest_fresh`、`last_captured_age` 与 `wait_fresh`，`AgentDriver` 与 Gemini Live 推流循环统一拒绝超过 `3s` 的过期旧帧，杜绝卡顿期间喂送旧画面导致盲点。
- **修复 Skydive 过期版本号 HTTP 403**：移除硬编码 `oai-client-version` 请求头，动态生成 `Landdive/{version} ({os}) SkydiveEvents/1` User-Agent。

### 全多 LLM 跨会话任务记忆引擎 (`src/task_memory.rs`, `src/llm/prompt.rs`, `src/config.rs`, `src/options.rs`, `src/main.rs`, `src/llm/agent.rs`, `src/bar.rs`)
- **脱敏原子存储与隐私隔离**：面向 OpenAI 兼容 / Anthropic / Gemini / 本地 Ollama 与 Gemini Live 的本地 `task_memory.jsonl` 记忆存储，落盘前强制经 `redact_secret` 脱敏与控制字符清洗，自动拒存密码管理器与敏感暂停会话；进程内互斥锁 + 文件排他锁 + 原子重命名（Unix `0600`），保留 30 天 / 400 条 / 2 MiB 上限。
- **双语相关度检索与防提示词注入围栏**：结合英文词 token 与中文 2-gram 重叠及时间衰减打分，召回结果以不可信历史参考围栏包裹注入系统上下文；开放 `--task-memory` / `--no-task-memory` / `--reset-task-memory` CLI、`--probe`/`--doctor` 统计以及「设置 → 常规设置」开关、条数/体积统计与一键清空按钮。

### 三协议推理强度 (`xhigh`)、加速通道 (`fast`) 与 HTTP 400 自动降级 (`src/llm/config.rs`, `src/llm/client.rs`, `src/session/planner/*`, `src/bar/planner.rs`, `src/bar.rs`)
- **多协议推理与加速调优**：`REASONING_EFFORTS` 扩展至 `xhigh`，新增 `LLM_REASONING_EFFORTS` 与 `LLM_SERVICE_TIERS`（`fast` → OpenAI `priority`、`flex`）；OpenAI 下发 `reasoning_effort`/`service_tier`，Gemini 映射 `thinkingBudget`（保留 `gemini-2.5-pro` 防 400 保护），Anthropic 自动启用 `thinking` 预算并移除不兼容 `temperature`；Planner 同步支持 `Effort` 与 `Fast` 配置；「设置 → 模型配置」新增全中文推理强度与加速通道选项并自动热切换。
- **第三方网关透明 400 降级**：遇不支持可选调优字段的兼容网关返回 HTTP 400 时，自动剥离对应字段并无感重试一次。

### 自更新 GitHub API 限流回退与安全加固 (`src/update.rs`)
- **`GH_TOKEN`/`GITHUB_TOKEN` 同源守卫与无 API 回退**：支持可选 GitHub 令牌（`GH_TOKEN` 优先、`Debug` 脱敏 `[REDACTED]`、严格禁止发送给自定义镜像或跨源重定向）；对 403/429 限流输出人类可读等待时长与配额建议；API 失败时自动回退 `github.com/…/releases/latest` 严格同源重定向并依次校验 `SHA256SUMS` / `SHA256SUMS.txt`（未列出安装包时降级仅提供发布页，绝不跳过校验），完整保留 Landdive 品牌常量与 `SHA256SUMS.minisig` 钩子。

### 控制条零空闲重绘、iOS 远程控制配置与规划器全中文汉化 (`src/bar.rs`, `src/bar/planner.rs`)
- **新增 `--mode ios` 远程控 iPhone 与实时镜像窗口**：接入 WebDriverAgent 远程控 iPhone 与桌面实时镜像窗口（支持 `--ios-wda-url` / `--ios-mjpeg-url` / `--ios-view`），在「设置 → 常规设置」新增全中文「iPhone / iOS (WebDriverAgent)」WDA 地址与「实时镜像窗口 / 仅文字回复」显示方式切换，并按连接与显示模式自动门控画布测试与显隐按钮。
- **规划器面板全面简体中文汉化**：完成 `src/bar/planner.rs` 全部标签、复查间隔、推理强度、极速加速 (Fast)、暂停/继续与活动流文案的简体中文汉化并同步更新单元测试断言。
- **消除唤醒词待机 30fps 空转**：新增 `BarState::mic_wave_active()` 与 `BarApp::step_mic_smoother()`，麦克风关闭待机时重置平滑器并停止无效重绘。
- **`fit_size()` 有限次重试**：新增 `MAX_RESIZE_RETRIES`（5 次）与精确剩余延迟调度，合成器丢失尺寸指令时有限重试、对齐后自动归零计数。

## v0.16.0 (2026-12-22) — 企业治理策略与脱敏审计、Visual Skills 技能库、三协议原生 Tool Calling 与全协议 SSE 流式引擎、8 工具 MCP 升级与全局热键

### 企业合规治理与脱敏审计底座 (`src/policy.rs`, `src/lib.rs`)
- **只读企业策略文件 (`policy.toml`)**：支持读取 `%ProgramData%\Landdive\policy.toml`（非 Windows 为 `/etc/landdive/policy.toml`，可通过 `LANDDIVE_POLICY_PATH` 覆盖），提供模型接口域名白名单（支持精确主机名、端口、IPv6 `[::1]` 与 `*.domain` 子域通配符）、强制开启高危人工确认、锁定运行安全模式（`Drive`/`Guide`/`Dry-run`）、追加企业敏感进程隐私黑名单、全局禁用 MCP 通道与开启审计日志等治理开关；文件缺失或无权限静默退回默认，解析异常记录 `runtime.log` 告警且绝不 panic。
- **结构化脱敏审计日志 (`audit.jsonl`)**：在 GUI Agent 执行循环与 MCP 通道统一接入 `record_audit`，所有字段落盘前强制经 `redact_secret` 脱敏，超出 1 MiB 自动截断轮转，保障组织可观测性与防密钥泄漏。

### Visual Skills 桌面技能资产库与 Ed25519 离线验签 (`src/skills.rs`, `src/bar/history_skills.rs`)
- **内置 6 大 Windows 桌面精选 SOP 与自定义技能 CRUD**：开箱内置「界面引导：查找系统设置」「整理下载目录」「屏幕内容速览与要点总结」「排查并定位高占用应用」「表格/文档重点区域圈注教学」「多步骤任务接管执行」6 个已认证技能，支持新建、编辑、删除自定义技能（内置技能受保护不可误删）、按 ID/名称检索以及从「任务历史」抽屉一键将历史指令「存为技能」。
- **Ed25519 离线签名认证**：沿用与 `src/license.rs` 同标准的 `ring` Ed25519 公钥对规范化载荷 `id|name|mode|prompt` 执行离线验签并标记 `verified` 认证徽章。

### MCP Server 升级至 8 个标准工具 (`src/mcp.rs`)
- **新增第 8 个工具 `desktop_list_skills`**：支持可选 `tag` 与 `query` 过滤，向 Claude Code、Codex、Cursor 等外部 Agent 暴露内置与自定义桌面 SOP 技能清单。
- **企业策略硬拦截与全链路审计**：所有 `tools/call` 调用前先评估当前生效的 `EnterprisePolicy`——`disable_mcp = true` 时直接拒绝，`force_agent_mode` 为 `Guide` 或 `DryRun` 时硬拦截全部 4 个写操作工具（`desktop_click`/`desktop_type`/`desktop_hotkey`/`desktop_open`）并仅放行观察、画布与技能查询工具；每次放行或拦截均写入脱敏审计记录。

### 多模型协议现代化与 Gemini Live 生产可用性 (`src/llm/client.rs`, `src/llm/agent.rs`, `src/llm/live.rs`, `src/llm/stream.rs`)
- **三协议原生 Tool Calling 与全协议 SSE 流式响应**：支持 OpenAI `tool_calls`、Anthropic `tool_use` 与 Gemini `functionCall` 原生结构化响应解析及对不兼容网关的自动透明降级；补齐 Anthropic `stream: true` 与 Gemini `:streamGenerateContent?alt=sse` 全协议流式预览与 `usage` 提取。
- **Gemini Live 代理隧道与长会话续传**：支持读取 `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY` 建立 HTTP `CONNECT` 代理隧道（含 Basic 鉴权）；启用 `contextWindowCompression.slidingWindow` 与 `sessionResumption` 自动续传句柄，突破单会话时长限制。
- **企业端点与进程隐私硬门控**：`LlmClient::new` 初始化即强制校验域名白名单，`AgentDriver` 自动应用企业安全锁与额外敏感进程隐私暂停拦截。

### 桌面 Pro 交互体验、全局呼出热键与零 Clippy 警告 (`src/config.rs`, `src/bar.rs`, `src/bar/hotkey.rs`, `src/overlay.rs`)
- **Windows 全局呼出快捷键 (`Alt+Shift+Space`)**：独立后台线程注册 Win32 `RegisterHotKey`，随时唤出并聚焦悬浮控制条；热键被占用时优雅降级写日志绝不崩溃，可在设置→常规页开关并持久化至 `ConfigFile.global_hotkey`。
- **透明画布自动淡出 TTL 全链路打通**：新增 `ConfigFile.ink_ttl_secs`（`0..=600` 秒）与设置页快捷档位（常驻 / 5s / 10s / 30s），覆盖层定时自动清理过期屏幕标注；同步展示企业策略生效横幅并锁定受控开关。
- **模块化拆分与全仓零 Clippy 警告**：将历史记录与技能库抽屉独立拆分至 `src/bar/history_skills.rs`，并彻底清零全仓历史 Clippy 警告（`cargo clippy --bin landdive --lib --tests -- -D warnings` 零告警）。

## v0.15.0 (2026-12-21) — 极限体积瘦身、MCP Server 开放、端到端隐私遮罩、Win32 底层引擎重构与商业桌面 Pro 体验

### 极限体积瘦身与可选唤醒词特性 (`Cargo.toml`, `src/wake/mod.rs`, `src/lib.rs`, `src/fonts.rs`)
- **拆分 `wake-word` 可选 Cargo Feature**：将 `tract-onnx`、`bzip2-rs`、`tar`、`rustfft` 移为可选依赖并纳入 `wake-word` feature（默认不编入标准版），大幅缩减 `landdive.exe` 产物体积与编译耗时；需要离线 Zipformer 本地唤醒词时可通过 `--features wake-word` 编译启用。
- **零破坏轻量兼容层 (`src/wake/mod.rs`)**：在标准轻量版下完整保留 `Chime`、`WakeEvent`、`WakeHandle`、`WakeKind`、`WakePhase`、`play_chime`、`run_headless` 与 `model::resolve_cached` 公开签名，触发唤醒词时优雅提示「标准轻量版未编译本地唤醒词，可用 --features wake-word 启用」；字体加载线程名统一为 `landdive-fonts`。

### 开放 MCP Server 协议接口 (`src/mcp.rs`, `src/options.rs`, `src/main.rs`)
- **新增 `landdive --mcp` / `landdive mcp`**：内置生产级 Model Context Protocol (MCP) JSON-RPC 2.0 over stdio 服务器（支持 `initialize` `2024-11-05`、`notifications/initialized`、`ping`、`tools/list`、`tools/call`），供 Claude Code、Codex、Cursor 等外部 Agent 安全调用本机桌面能力；独立隔离协议 `stdout` 句柄并将底层诊断日志重定向至 `stderr`，杜绝任何杂散日志污染协议流。
- **7 个安全门控标准工具**：提供 `desktop_observe`（截屏 + UIA `#N` 控件树，自动涂黑密码区并阻断敏感密码管理器截屏）、`desktop_click`、`desktop_type`、`desktop_hotkey`、`desktop_open`、`desktop_ink_annotate`、`desktop_ink_clear`；所有动作强制经 `safety::check_dangerous` 与 `win_open` 白名单前置拦截（严禁绕过 `Alt+F4`/`Win+R`/`Shift+Delete`/`rm -rf`/高危脚本等安全门），并享有自窗口与 Windows UIPI 防护。

### Windows 底层引擎重构 (`src/backend/*`, `src/readback*`)
- **常驻单 MTA UIA 线程 + 受控分层 BFS + 敏感区采集 (`src/backend/win_uia.rs`)**：废弃 `spawn_blocking` COM 线程创建与无上限子树遍历，改为单飞去重常驻线程 + 有界 BFS、过滤 `IsOffscreen` 幽灵控件并支持 `Document` 富文本控件；收集 `IsPassword` 与密码管理器黑名单窗口区域至 `sensitive_rects` / `is_sensitive_app`，新增 `snapshot_foreground_with_capture` 直传物理捕获尺寸。
- **DXGI 静止帧零拷贝复用、实时捕获几何与竖屏清晰缩放 (`src/backend/win_capture.rs`, `src/backend/capture.rs`)**：桌面静止且光标未变时零拷贝复用缓存帧，补齐首帧 GDI 光标兜底，新增 `Capture::live_geometry` 实时坐标几何暴露，并修复竖屏分辨率被过度压扁的问题。
- **KnownFolder 目录解析、`.lnk` 索引缓存与 SAPI 抢占播报 (`src/backend/win_open.rs`, `src/readback*`)**：使用 `SHGetKnownFolderPath` 兼容 OneDrive/自定义目录并提供 60s 快捷方式内存缓存；Windows SAPI 升级为单专用常驻 COM 线程，新播报即时打断旧播报并支持指定播放设备与播报状态查询。

### 端到端隐私遮罩、异步帧流水线与任务历史 (`src/history.rs`, `src/llm/stream.rs`, `src/llm/agent.rs`)
- **全链路像素级敏感区涂黑与密码管理器暂停**：主视觉模型帧与 Grounder 干净帧均先通过 `mask_sensitive_rects` 涂黑密码框再编码发送，并由 `spawn_blocking` 异步卸载编解码负载；检测到敏感密码管理器时暂停上传并安全交还人工接管。
- **动作后帧同步与本地脱敏任务历史 (`src/history.rs`)**：动作后等待新帧避免画树时序撕裂，自动将每次任务的步数、Token、预估费用、耗时与结果摘要脱敏落盘至 `history.jsonl`（滚动保留最近 500 条）。

### 商业桌面 Pro 交互体验 (`src/ink.rs`, `src/tray.rs`, `src/bar.rs`)
- **透明画布 TTL 自动过期与收起态一键清画布**：支持为透明标注设置默认 TTL 自动清理，收起态悬浮条与系统托盘右键菜单均支持一键清空桌面标注与快捷切换 Drive / Guide / Dry-run 三种模式。
- **任务历史抽屉、60s 高危确认自动拒绝与输入框历史回溯**：悬浮条新增任务历史面板（支持状态/费用卡片、复制与再次执行）；高危确认横幅增加 60 秒 Fail-Safe 自动拒绝倒计时；输入框支持 `↑` / `↓` 键快速回溯历史指令。

## v0.14.0 (2026-12-21) — 商业化发布基建、安全底座加固、多模型引擎升级与全面品牌统一

### 商业发布、Windows 安装包、自更新与开源合规 (`src/update.rs`, `packaging/`, `.github/workflows/release-windows.yml`, `LICENSE`, `THIRD_PARTY_NOTICES.txt`)
- **修复并升级自更新链路 (`src/update.rs`)**：统一 Windows 安装包产物命名为 `Landdive-{version}-x86_64-setup.exe`（兼容匹配 `SHA256SUMS` 与 `SHA256SUMS.txt`），静默升级参数升级为 `/WAITPID={pid}` + `/RESTARTLANDDIVE=1`，HTTP `User-Agent` 统一为 `landdive/{version}`，主推 `LANDDIVE_NO_AUTO_UPDATE` / `LANDDIVE_UPDATE_URL` 并兼容回退读取旧 `FREEFALL_*`，预留 `SHA256SUMS.minisig` 离线签名清单检测钩子与明确日志，全面清理 `--check-update` / `--update` 品牌文案。
- **嵌入 Windows Application Manifest (`packaging/landdive.manifest`, `packaging/landdive.rc`)**：声明 `requestedExecutionLevel="asInvoker"`、Windows 10/11 `supportedOS`、`dpiAware=true/pm`、`dpiAwareness=PerMonitorV2` 与 `longPathAware=true`，由 `embed-resource` 编译期直接内嵌进 `landdive.exe`。
- **全新商业 Windows 安装包与发布流水线 (`packaging/windows/landdive.iss`, `packaging/windows/render-manifests.py`, `.github/workflows/release-windows.yml`)**：采用全新独立 `AppId` GUID，支持英/简中双语向导、桌面快捷方式、开机自动启动与 PATH 注册；`[Code]` 段真正实现 `/WAITPID=<pid>` 进程退出轮询等待与 `/RESTARTLANDDIVE=1` 自动重启，预留 Azure Trusted Signing / SignTool 代码签名位；重写面向 Landdive 的 WinGet + Scoop 清单渲染脚本；新增 Tag `v*` 自动测试、瘦身构建、条件签名、打包与发布 GitHub Release 工作流。
- **开源合规声明 (`LICENSE`, `THIRD_PARTY_NOTICES.txt`)**：完整保留上游 `colonelpanic8/freefall` (`Copyright (c) 2026 Ivan Malison`) MIT 版权并追加 `Copyright (c) 2026 Landdive Contributors`，提供涵盖 `ring`、`webpki-roots`、`tiny-skia`、`clipboard-win`、`eframe`/`egui` 等 Windows 构建关键依赖的完整第三方许可声明。

### 多模型协议引擎、成本熔断与预设升级 (`src/llm/*`)
- **协议健壮性与推理模型兼容**：修复 `trim_history` 角色交替导致的 Anthropic HTTP 400 与 Gemini 连续同角色合并；三协议支持 HTTP 429/5xx 指数退避重试（尊重 `Retry-After`）；兼容 OpenAI `o1`/`o3`/`o4-mini`/`gpt-5`（`max_completion_tokens`）、Anthropic System Prompt Caching 及 Gemini 思维链过滤与 `2.5-pro` 参数；探测图升级为 `64×64`。
- **Token/费用统计与预算/死循环熔断**：新增 `LlmUsage` 统计与 USD 费用估算，默认 `max_steps` 收敛至 `25`，支持 `max_budget_usd` 预算上限与连续无进展自动熔断；向 Grounder 传递无污染原图并支持 `[0, 1000]` 归一化坐标系。
- **厂商预设升级与安全加固**：新增 `landdive-cloud`（托管网关预留）、`doubao`（火山方舟）、`kimi`（Moonshot Vision），移除 `skydive` 预设引导；Gemini Live 移除 URL 明文 `?key=` 改用 `x-goog-api-key` 请求头并补全动作工具集；强化 `safety.rs` LOLBins 拦截与 `Debug` 密钥脱敏。

### 安全底座、体积瘦身与 Windows 底层止血 (`Cargo.toml`, `src/secrets.rs`, `src/license.rs`, `src/config.rs`, `src/output.rs`, `src/backend/*`)
- **Windows DPAPI 静态加密与脱敏**：API Key 落盘前自动经 Win32 `CryptProtectData` 加密为 `dpapi:...` 密文，启动透明解密并支持从旧 `%APPDATA%\freefall\config.toml` 自动迁移；运行日志与崩溃报告落盘强制脱敏；移除顶层 `deny_unknown_fields` 并增加 `schema_version`。
- **Open-Core 离线授权与体积瘦身**：新增 `src/license.rs`（基于 `ring` Ed25519 离线验签的 `Free`/`Pro`/`Team`/`Enterprise` 权益底座）与 `src/brand.rs` 品牌常量中心；启用 `[profile.release]` 体积瘦身配置并裁剪非默认可选依赖。
- **Windows 底层输入与安全加固**：新增 UIPI 提权窗口探测阻断、长中文/多行文本无痕剪贴板粘贴（规避污染 Win+V 历史）、`win_open` 严格 URI 白名单与高危脚本黑名单、`GlobalEscStop` 永锁修复。

### 桌面 UI/UX 与全中文品牌统一 (`src/bar.rs`, `src/tray.rs`, `src/overlay.rs`, `src/single_instance.rs`)
- **首启体验与交互加固**：首次启动未配置模型时自动展开中文新手引导卡片与隐私告知；高危操作确认弹窗支持托盘隐藏态自动唤出与全中文化；日志队列设置 1000 条上限防长会话内存膨胀。
- **品牌清理与商业设置项**：彻底清理悬浮条、托盘、透明画布窗口类（`LanddiveOverlayWindow`）与单实例提示中的 `Freefall` / `Skydive` 残留；设置页开放 Windows「窗口始终置顶」「开机自动启动」与「版本与授权 (Free / Pro)」入口。

## v0.9.1 (2026-12-19) — 极简全中文界面重塑、热切换模型、视觉连通实测与一键打开 QQ/微信

### 重大 Bug 修复（按 `poteto-engineering-governance` 全部转化为永久属性测试）
- **根治自定义 LLM 指令被原版 Skydive Planner 劫持**：`Session::pair` 在 `uses_custom_llm()` 时强制禁用原版 Skydive Codex Planner，解决开启 `[planner]` 后发指令毫无反应的问题。
- **修复运行期间切换模型卡死在旧模型**：设置保存时若活跃会话的模型配置发生变更，自动优雅停止旧会话并立即用新模型热重连。
- **升级「测试连接」为真实多模态视觉探测**：发送极小 `8×8` 测试 JPEG，直接识别纯文本模型并提示更换视觉多模态模型；同时任务报错后在状态栏红色常驻显示，不再 1ms 洗回 `就绪`。
- **支持 1ms 秒开本机 QQ / 微信 / Steam / WPS 等已安装应用 (`src/backend/win_open.rs`, `src/llm/instant.rs`)**：新增 Windows 开始菜单与桌面 `.lnk` 智能发现器（自动跳过卸载程序快捷方式），输入「打开QQ」「打开微信」零模型直达。
- **修复「语音」按钮图标与文字重叠及 `✓` 缺字方块**：修正 `Lead::Mic` 居中偏移，替换 `egui` 缺失字形符号为 `[OK]` / `[失败]`。

### UI 极简化与 100% 全中文汉化 (`src/bar.rs`)
- 自定义 LLM 模式下设置页由 8 个标签页精简为 **4 个核心中文标签页**（`模型配置` / `语音与播报` / `常规设置` / `诊断`），移除顶栏重复模型胶囊与原版 Skydive 冗余麦克风/规划器控件。
- 彻底汉化「常规设置」「诊断」「屏幕切换」与状态栏全部残留英文。

## v0.9.0 (2026-12-18) — 四级分拆提准、免费双向语音闭环与全中文体验大升级

### 分拆提准引擎（中小模型桌面操控大幅提速提准）
- **Level 1 · 零模型瞬间命令路由 (`src/llm/instant.rs`)**：对“打开记事本/计算器/设置/终端/桌面/下载/网址”“向下/向上滚屏”“复制/粘贴/全选/撤销/保存/切窗口/显示桌面/截图/回车”“直接打字”“清空画布”等高频单一意图 1ms 本地直达（0 Token、100% 精准），并自动识别复合多步骤指令交回大模型，严格经过 `AgentMode` 与安全门控。
- **Level 2 · Win32 UIA `#N` 控件编号直点 (`src/llm/prompt.rs`, `src/llm/agent.rs`)**：新增 `click_element` 与 `type_element` 动作，直接按本轮未缩放 UIA 物理像素中心点精准点击与输入，彻底解决小模型猜坐标偏移问题。
- **Level 3 · Planner + Grounder 双模型定位分拆 (`src/llm/config.rs`, `src/llm/client.rs`, `src/llm/agent.rs`)**：新增 `GrounderConfig` 与 `point` 定位动作；强推理主模型描述目标元素后，优先 0ms 本地 UIA 名称匹配，未命中再自动委托轻量视觉定位器（如本地 Ollama `qwen2.5vl:7b`）调用 `LlmClient::locate_target` 精准定位。
- **清晰阶段进度反馈**：悬浮条实时展示 `截屏与 UIA 感知` → `模型推理` → `定位器查找` → `动作执行` 分步状态。

### 免费双向语音闭环 (`src/llm/stt.rs`, `src/readback.rs`)
- **免费语音输入（STT → LLM）**：新增 `SttBackendKind::WindowsNative`（默认开箱免 Key，隐藏 PowerShell 调用微软系统内置 `SpeechRecognitionEngine` 离线识别）以及 5 组一键 `STT_PRESETS`（Windows 原生免费离线、本地 `whisper.cpp`、硅基流动 `SenseVoiceSmall` 免费额度、Groq `whisper-large-v3-turbo` 免费额度、OpenAI `whisper-1`）。
- **免费中文语音播报（TTS）**：升级 `src/readback.rs` 自动优选已安装的免费微软中文语音包（`zh-CN` / `Yaoyao` / `Huihui` / `Kangkang`），支持设置页一键 **「试听播报」**。

### 全中文极简交互与诊断 (`src/bar.rs`, `src/options.rs`, `src/protocol.rs`)
- 全面中文化悬浮控制条按钮与设置标签页（`模型与大脑` / `通用` / `账号` / `语音与播报` / `唤醒词` / `快捷动作` / `规划器` / `诊断`）。
- 新增 **首次启动 3 步新手引导条**（配置就绪后自动隐藏）。
- 设置页新增瞬间命令开关、双模型定位器 Grounder 折叠面板、免费 STT 预设芯片与 TTS 试听按钮。
- 新增 `--no-instant`、`--grounder-*`、`--stt-backend`、`--stt-preset` CLI 参数并在 `--probe` 中完整展示状态。

## v0.8.2 (2026-12-18) — 剪贴板粘贴修复、UI/协议联动打磨与全仓安全治理验收

### 修复与体验升级
- **彻底修复 Windows 输入框无法粘贴问题**：在 `Cargo.toml` 中为 `egui-winit` 显式开启 `clipboard` 特性（启用 `arboard` / `clipboard-win`），打通全界面原生 `Ctrl+V` / `Ctrl+C` / `Ctrl+X`；并在 `Settings → Model / LLM` 的 Base URL、Model 名称与 API Key 输入框旁新增原生 Win32 **「粘贴」** 一键按钮（自动去除首尾空白与换行）。
- **修复悬浮条 `Voice` 按钮图标与文字重叠**：在 `button_raw` 中为 `Lead::Mic` 与 `Lead::Spinner` 分配精确图标宽度。
- **修复协议切换与 `Skydive` 预设状态不同步**：新增 `LlmConfig::set_provider()` 并在 CLI `--provider` / `--llm-base-url` 与 UI 手动切换协议时自动同步预设、默认地址与模型；`requires_api_key()` 仅对本机回环地址与 Skydive 免密；设置页状态清晰区分缺少 Base URL / Model / API Key。
- **增强推理型视觉大模型兼容**：将 `DEFAULT_MAX_TOKENS` 由 `1024` 提升至 `4096`，完整兼容带长思维链的视觉大模型，并统一 HTTP User-Agent 与 Referer 为 `landdive`。

### 工程治理与安全加固（`poteto-engineering-governance`）
- **安全反例修复**：
  - `win_open::validate_target`：新增拦截 Windows UNC 远程共享路径（`\\` / `//`）、带空格引号路径参数绕过（`"C:\Program Files\evil.bat" arg`）以及 NTFS ADS 流绕过（`evil.bat:$DATA`）。
  - `llm::safety::check_dangerous`：增加连续空白/Tab 归一化匹配，阻断 `rm  -rf` / `reg   delete` 等多空格绕过，补充 `cmd.exe /c` / `Remove-Item -Recurse` / `Format-Volume`。
  - `llm::prompt::translate_action`：为滚动增量增加有限数校验与限幅，避免 `NaN` / `±Inf` 序列化为 JSON `null`。
  - `llm::config::redact_secret`：扩展脱敏前缀（`nvapi-`、`gsk_`、`xai-`、`hf_`、`ghp_`、`github_pat_`、`Basic`）。
- **机械化契约与属性测试**：新增 `tests/governance_contracts.rs`（4 项文档/代码一致性与防密钥泄漏契约）与 `tests/property_invariants.rs`（9 项属性与不变量回归测试），删除上游遗留无引用旧文档 `docs/protocol.md`（15.3 KB）。

## v0.8.1 (2026-12-17) — 品牌更名 Landdive 与全新 `LDive` Logo 发布

- **项目全面更名为 `Landdive` (`landdive`)**：Crate / 二进制可执行文件更名为 `landdive.exe`，默认配置与状态目录迁至 `%APPDATA%\landdive\config.toml` 与 `%LOCALAPPDATA%\landdive`，Windows 托盘、悬浮条标题、单实例锁与 `--probe` 诊断标题同步更新。
- **全新 `LDive` 视觉品牌系统 (`scripts/generate-brand.py`)**：重绘深海蓝-电光天青渐变俯冲图标与 **`LDive`** 徽章，覆盖明暗双主题 SVG/PNG Wordmark、悬浮条图标以及内嵌至 `landdive.exe` 的 7 分辨率 Windows `.ico` 图标（16px–256px）。
- **演示动画与文档同步升级**：重新生成内嵌 `LDive` 徽章的 3 组高清 GIF 演示动画，更新全套中文技术文档与 GitHub 仓库 `JonePoon/landdive`。

## v0.8.0 (2026-12-17) — Windows 多 LLM 深度改造版

### 核心新增
- **内置纯 Rust 多模态多 LLM 视觉 Agent 引擎 (`src/llm/`)**：
  - 原生支持 **OpenAI 兼容**（`/v1/chat/completions`）、**Anthropic Claude**（`/v1/messages`）与 **Google Gemini**（`:generateContent` Header 鉴权）三套协议，保留可选 **OpenAI Skydive** WebRTC 链路。
  - 内置 **12 个一键厂商预设**：OpenAI、DeepSeek、阿里通义千问 (DashScope)、智谱 GLM、硅基流动 (SiliconFlow)、OpenRouter、Anthropic Claude、Google Gemini、Ollama 本地、LM Studio 本地、自定义 OpenAI 兼容、OpenAI Skydive。
  - 强容错 JSON 解析器（自动剥离 `<think>` 推理标签、Markdown 代码块与常见动作别名）及图像等比缩放与坐标精确反算。
  - 三种安全运行模式：**`Drive`（自动操控）**、**`Guide`（仅标注指导）**、**`Dry-run`（演练预览）** 与 Windows 高危操作自动拦截弹窗确认机制。
  - 原生 Windows WASAPI (`cpal`) 16kHz 录音与 OpenAI 兼容 Whisper `/v1/audio/transcriptions` 语音转文字（STT）。
  - 全链路 API Key 脱敏（日志、报错、`--probe`、UI 均自动替换为 `[REDACTED]`）。

### 微软 Windows 原生深度适配 (`src/backend/`, `src/readback.rs`)
- 新增 **Win32 `IUIAutomation` 前台控件树感知 (`src/backend/win_uia.rs`)**：自动回避自身窗口、严格屏蔽 `IsPassword` 密码框及其整棵子树、1500ms 超时保护。
- 新增 **Win32 `ShellExecuteW` 安全打开应用/目录/链接 (`src/backend/win_open.rs`)**：支持中英文常见微软应用与用户目录别名，默认拦截危险 URI 协议与高危脚本扩展名。
- 新增 **全局 `WH_KEYBOARD_LL` 双按 `Esc` 急停 (`src/backend/win_hooks.rs`)**：任意前台窗口 750ms 内连按两次真实 `Esc` 立即停止任务并释放所有修饰键。
- 升级 Windows 中文与 Emoji 输入（`SendInput` + `KEYEVENTF_UNICODE` 代理对原子发送 + 3ms 节流）及完整 Windows 命名快捷键映射。
- 修复 Windows SAPI 本地语音播报（`--speak-labels`）在中文系统下 PowerShell GBK 代码页乱码与窗口闪烁问题。

### 悬浮控制条、配置与构建 (`src/bar.rs`, `src/config.rs`, `src/options.rs`, `Cargo.toml`)
- 悬浮条新增首个设置标签页 **`Model / LLM`**（一键预设、密钥掩码与显隐切换、控制模式、UIA/确认开关、STT 配置与异步 **Test Connection** 连通测试）。
- 彻底解除 ChatGPT 登录阻塞；展开条新增模型徽章、模式快切芯片与 Windows `Voice` 录音转写按钮；Windows 下隐藏 Linux 专属 Hyprland/Portal 选项。
- 增强 `--probe` / `--doctor` 展示 `LLM Backend` 与 Windows UIA 状态。
- 将 `openh264` / `opus` / `webrtc` 移入可选 `skydive-rtc` feature，使 `freefall.exe` 主程序在 Windows MSVC 上零 NASM / CMake 依赖即可直接编译。
- 新增全套中文文档与 3 组可复现高清演示动画 GIF (`scripts/generate-demos.py`)。
