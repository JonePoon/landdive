# Landdive 多机器人工程团队（Engineering Crew）

Landdive 的工程 Crew 是一个内嵌在 `landdive` 进程中的多机器人编码编排系统（`landdive::crew`）。外部 AI 工具（Alma、Claude Code、Codex、Cursor 等）可以通过 **MCP stdio 工具** 启动并实时接管 Crew；本地开发者也可以直接通过 **`landdive crew` 实时交互控制台** 边跑边聊、随时纠偏、暂停或急停，并离线浏览本地预置的工程技能库。

---

## 1. 设计理念与 Skydive 实时控制的借鉴点

Crew 借鉴了 Skydive 实时会话“**控制面与会话生命周期解耦、用户随时介入而不打断模型推理链路**”的思路：

1. **非阻塞启动（Non-blocking `start`）**：`CrewOrchestrator::start` 只在调用时做 DAG 校验与状态切换，随后通过 Tokio `Handle::spawn` 在后台运行 coordinator 并立即返回。MCP 的 `serve_streams` 是串行处理 JSON-RPC 行的，非阻塞启动保证 `crew_start` 毫秒级返回，绝不卡死后续控制指令。
2. **持久会话句柄 + 事件广播**：`CrewOrchestrator` 内部是 `Arc<Inner>`，可以廉价 `Clone`，同时存入 `McpServer.crew` 与全局共享槽 `crew::global_slot()`（短锁、绝不跨 `await` 持锁）。外部既可主动查询 `status()` 快照，也可通过 `subscribe()` 订阅广播事件流。
3. **控制指令零 token 即时生效**：`pause()` / `resume()` / `stop()` / `status` 等控制命令在 `parse_control_directive` 层被确定性解析，直接作用于运行状态与 `CancellationToken`，不需要再发一轮 LLM 请求。`steer` 文本进入共享 steering 队列与各 bot 的 mailbox，在模型下一轮工具循环（`drain_steering`）中被消费。
4. **随时急停与资源回收**：`stop()` 取消根取消令牌（打断在途 HTTP 请求并终止子进程树）、将非终态任务立即标记为 `Cancelled`、整体状态转为 `Stopped` 并释放全部文件锁。
5. **MCP 查询有界等待**：`crew_status` 默认返回瞬时快照；传 `wait_secs` 时内部 clamp 到 `0..=5` 秒并用 `tokio::time::timeout` 兜底，一旦状态、任务进度或事件数变化立即提前返回，不会阻塞 `serve_streams` 等待整个工程完成。

---

## 2. 六机器人阵容与权限分工

默认阵容由 `default_bot_roster()` 定义（6 个角色）：

| ID | 中文名 | 角色定位 | `write_files` | `run_commands` | 挂载的代表性内置技能 |
|---|---|---|---|---|---|
| `planner` | 主控规划 | 先复述目标与最小改动边界，明确数据结构与不变量，输出五字段任务卡 JSON DAG；只读分析不改代码 | false | true | `poteto-mode-core`、`mstack-think-spec` |
| `builder` | 开发执行 | 仅在任务卡 `write_scope` 内编码，优先 TDD 写测试再实现，完成后 `finish` 汇报变更 | **true** | true | `mstack-build-tdd`、`poteto-principles` |
| `reviewer` | 独立审查 | 独立上下文审查逻辑 bug、越界改动、测试删改弱化与边界违反，输出 `approve` JSON 结论 | false | true | `mstack-verify-review`、`poteto-principles` |
| `verifier` | 独立验收 | 只读复核真实命令与测试证据，按四态裁决给出验收意见 | false | true | `mstack-verify-review` |
| `governor` | 工程治理看门狗 | 按 poteto R1/R2/R3 与 scope-lock 检查文档膨胀、测试退化、越界修改 | false | true | `poteto-governance` |
| `researcher` | 代码调研 | 只读检索代码库、梳理调用链与依赖事实，供规划与开发参考 | false | true | `poteto-mode-core` |

`CrewConfig.max_parallel_tasks`（默认 2）会被编排器 clamp 到 `1..=8`；`max_retries_per_task` 默认 2（最大尝试次数 = `max_retries_per_task + 1`）；`max_total_llm_calls` 默认 200 作为全局 LLM 调用预算熔断器。`CrewConfig` 还支持 `max_bot_turns`（默认 24）、`command_timeout_secs`（默认 300 秒）、`require_review`（默认 true）、`planner_bot`（默认 `"planner"`）。

---

## 3. poteto 与 mstack 技能如何协同

Crew 把 poteto（pstack）的**工程治理原则**与 mstack 的**阶段化执行流程**组合在同一张任务卡里：

- **poteto / pstack 与治理（R1–R3）**
  - 核心模式与原则：内置 `poteto-mode-core`（首句复述目标、数据形状先行、渐进披露、结论必须验证）、`poteto-principles`（最小改动、先减后加、边界纪律、幂等等八项原则），以及 pstack 原包的 `poteto-mode`。
  - 治理 R1/R2/R3：内置 `poteto-governance` 与本机 `poteto-engineering-governance`（位于 `~/.config/alma/skills/poteto-engineering-governance`，会被自动扫描）。R1 主张文档规范转代码/lint/测试；R2 主张把历史 bug 转为属性测试与不变量证明/反例；R3 要求先建安全网再做激进重构，严禁删测试凑通过。
- **mstack 流程链**
  - 规划段 `think` / `spec`：动手前先想清楚“值不值得做、方案怎么拍板”（外部 mstack `think`），再输出带可写范围与验收命令的五字段任务卡（内置 `mstack-think-spec`）。
  - 执行段 `build` / `tdd`：基线测试先行、只改可写范围（内置 `mstack-build-tdd`）。
  - 验收与范围锁段 `review` / `verify` / `scope-lock`：review 与 verify 分离、独立审查与四态验收（内置 `mstack-verify-review`），以及 `mstack-scope-lock`（严禁越界修改、外发或不可逆操作必须由用户亲自发起）。

---

## 4. 验收铁律：为什么编排器亲自跑、待补验绝不算通过

1. **编排器亲自执行验收脚本**：模型不能靠自述“我测试过了”来宣告完成。每个任务卡的 `acceptance`（`name` / `command` / `timeout_secs` / `min_tests`）由编排器通过 `run_acceptance` 在工作区真实执行，捕获退出码、超时、取消与测试条数，产出 `VerdictRecord`。
2. **四态裁决**：`Verdict` 只有 `Pass`（通过） / `Fail`（不通过） / `NotVerified`（待补验） / `Blocked`（阻塞） 四态，`is_pass()` **仅对 `Pass` 返回 true**。
   - 测试命令若未解析到任何 passed 用例（0 条测试），不能判通过；
   - 没有可执行验收脚本、未跑真实路径或 planner 拆解失败降级为单任务卡时，任务只能落入 `Unverified`（待补验）。
3. **整体状态诚实映射**：只有**全部任务都是 `Done`** 时整体才是 `Completed`；只要存在 `Unverified` / `Blocked` / `Failed`，整体一定是 `CompletedWithIssues`（急停为 `Stopped`）。
4. **终态可继续派活**：CLI 控制台在任务进入终态时会打印每张任务的裁决、退出码、`passed_tests` 以及“待补验/阻塞原因”，并提示「输入新目标可继续派活，输入 /quit 退出」。

---

## 5. 可写范围锁（scope-lock）与越界哈希检查

- **`write_scope` 硬边界**：`CrewTask.write_scope` 为空数组时**严格只读**。写文件工具依次校验：当前 bot 有 `write_files` 权限 → 当前模式为 `Drive` → `normalize_rel_path` 防止 `..` 逃逸工作区 → 拒绝写 `.git` → `path_in_scope` 在 `write_scope` 内 → 当前任务在 `FileLockTable` 中持有该文件的写锁 → canonicalize 后父目录仍在工作区内（防符号链接逃逸）。
- **越界磁盘哈希复核**：无论 bot 通过 `write_file` 还是 `run_command` 修改磁盘，编排器都会在任务执行前后对工作区文件计算 **SHA-256** 快照，由编排器亲自做 out-of-scope 哈希检查。发现 `write_scope` 之外的文件被改动，会将任务判失败并记录越界证据（**编排器不会自动删除或回滚越界文件**，以免误删用户数据）。
- **Windows 路径大小写**：路径比较在 Windows 上大小写不敏感，非 Windows 上大小写敏感。

---

## 6. 技能目录发现与 `extra_skill_dirs` 配置

`SkillLibrary::discover(workspace, extra_dirs, include_builtins)` 会自动合并以下目录（优先级：`extra_dirs` > workspace 的 `.agents/.claude/.cursor/skills` > 用户 home 目录 > 内置技能；同名 `id` 后加载的高优先级目录覆盖前者）：

- **内置技能（7 个）**：`poteto-mode-core`、`poteto-principles`、`poteto-governance`、`mstack-think-spec`、`mstack-build-tdd`、`mstack-verify-review`、`mstack-scope-lock`。
- **用户 home 自动扫描目录**（通过 `USERPROFILE` / `HOME` 解析，绝不硬编码用户名）：
  - `~/.claude/skills`
  - `~/.codex/skills`
  - `~/.config/alma/skills`（包含本机 `poteto-engineering-governance`）
  - `~/.config/landdive/skill-packs/mstack/skills`（本机已预置 mstack 包）
  - `~/.config/landdive/skill-packs/pstack/skills`（本机已预置 pstack/poteto 包）

Crew CLI 与 MCP 在构造 `extra_dirs` 时还会显式合并 `default_crew_skill_dirs()`（检测存在的 `mstack`/`pstack` 目录并去重）与你额外指定的目录：

- MCP `crew_start.extra_skill_dirs` / `crew_skills.extra_dirs`：字符串数组，传**包含各技能子目录的父目录**最干净（也可传单个技能目录）。
- CLI `--crew-skill-dir <DIR>`（可重复）：追加额外扫描目录。

> 技能匹配机制：每个 bot 会先带上 `BotSpec.skill_ids` 的显式技能包，再按任务文本关键词自动检索最多 3 个相关技能组装 `skill_prompt_bundle`；运行中 bot 可通过 `read_skill` 工具按 `skill_id` 读取同包的 `references/`、`playbooks/` 等资源文件。

---

## 7. MCP 5 个 Crew 工具（总工具数 13）

启动方式：`landdive mcp` 或 `landdive --mcp`（JSON-RPC 2.0 over stdio，一行一个请求）。MCP Server 共暴露 **13 个工具**：原有 8 个桌面工具 + 5 个 Crew 工具。

企业策略边界：
- `disable_mcp = true` 拦截全部 MCP 调用；
- `force_agent_mode` 锁定为 `Guide` / `DryRun` 时，`crew_start`（已加入 `WRITE_TOOLS`）会被直接拦截，且即使构造 `CrewConfig` 时也会被强制使用锁定模式；
- `crew_status` / `crew_skills` 是只读工具；`crew_control` 的 `pause` / `resume` / `stop` **不受只读策略拦截**，保证用户永远能暂停或停止正在运行的 Crew；
- 所有响应与审计日志绝不包含 `api_key`（`summarize_tool_target` 对 `crew_steer` 只记录字符数、对 `crew_start` 只截断记录 goal 摘要）。

### 7.1 `crew_start`（写工具）

参数：`goal`（string，与 `tasks` 至少给其一）、`tasks`（array 可选五字段任务卡数组）、`workspace`（string，默认当前目录）、`extra_skill_dirs`（string[]）、`model`（string）、`mode`（`"drive"|"guide"|"dry-run"`，默认取 `base_llm.agent_mode` 并受策略锁约束）、`base_url`（string）、`provider`（string，支持 `openai-compatible` / `anthropic` / `gemini` / `skydive` 及 `deepseek`/`qwen`/`kimi` 等别名）、`replace`（boolean，默认 false）。

已有正在运行（`Running`/`Paused`）的 Crew 时默认返回明确错误提示先 stop；`replace=true` 会先 `stop()` 旧实例再启动。

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"crew_start","arguments":{"goal":"在 src_out 下生成 hello.txt 并跑验收","workspace":"D:/proj","mode":"drive"}}}
```

成功返回（`content[0].text` 为 JSON 字符串）：
```json
{"goal":"在 src_out 下生成 hello.txt 并跑验收","message":"已启动，可用 crew_status 查看进度、crew_steer 实时插话","mode":"Drive","started":true,"state":"running","workspace":"D:/proj"}
```

### 7.2 `crew_status`（只读）

参数：`wait_secs`（number，0..=5，默认 0）。未启动过 Crew 时返回 `state = "Idle"` 的正常成功结果：

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"crew_status","arguments":{"wait_secs":2}}}
```

未启动时返回文本：
```json
{"state":"Idle","tasks":[],"recent_events":[],"message":"尚未启动工程 Crew"}
```

启动后返回 `CrewStatus` 的完整 serde JSON（字段：`state`（snake_case，如 `"running"`）、`goal`、`restatement`、`tasks`（含 `status`、`verdicts` 等）、`active_bots`、`llm_calls`、`recent_events`）。

### 7.3 `crew_steer`（实时插话）

参数：`text`（必填非空 string，空文本返回参数错误 `isError: true`）。

```json
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"crew_steer","arguments":{"text":"@开发 优先处理登录模块，注意向后兼容"}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"crew_steer","arguments":{"text":"暂停"}}}
```

返回：
```json
{"ok":true,"status_state":"paused","message":"已执行指令：暂停"}
```

### 7.4 `crew_control`（程序化控制）

参数：`action`（必填枚举 `"pause" | "resume" | "stop"`）。

```json
{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"crew_control","arguments":{"action":"stop"}}}
```

未启动 Crew 时返回正常 JSON（不报错不 panic）：
```json
{"ok":false,"message":"当前没有运行中的 Crew"}
```

### 7.5 `crew_skills`（只读，离线可用）

参数：`query`（可选过滤词）、`extra_dirs`（可选额外目录数组）、`workspace`（可选）。不需要 LLM API Key，也不启动 Crew 或打开桌面 Backend。`description` 截断至 200 字防超长响应。

```json
{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"crew_skills","arguments":{"query":"poteto-mode"}}}
```

返回文本结构：
```json
{"count":3,"skills":[{"id":"poteto-mode","name":"poteto-mode","description":"...","builtin":false,"source":"C:\\Users\\...\\skill-packs\\pstack\\skills\\poteto-mode","dir":"..."}]}
```

---

## 8. CLI 用法与实时交互控制台

### 8.1 子命令与 Flag 对照

`normalize_crew_subcommand` 支持子命令别名（也支持纯 flag 写法）：

| 子命令写法 | 等价 Flag 写法 | 说明 |
|---|---|---|
| `landdive crew` | `landdive --crew` | 进入交互控制台；无初始 goal 时提示输入目标（`/quit` 退出） |
| `landdive crew skills` | `landdive --crew --crew-skills` | 离线列出技能统计与明细（`ID \| 名称 \| 来源 \| 简介`），退出码 0，无需 API Key |
| `landdive crew run 修一下测试` | `landdive --crew --crew-goal "修一下测试"` | 用指定目标立即启动控制台会话 |
| `landdive crew run 修bug --crew-workspace D:/proj` | `landdive --crew --crew-goal 修bug --crew-workspace D:/proj` | `run` 后连续非 `--` 词拼成 goal，后续 flag 原样透传给 clap |

可用 flag（位于 `--help` 的 `Engineering Crew` 分组）：
- `--crew`：启动实时控制台（与 `--bar`、`--mcp`、`--probe`、`--login`、`--ui` 互斥，且不会打开桌面截图 Backend）。
- `--crew-skills`：离线打印技能后退出（单独使用也可生效）。
- `--crew-skill-dir <DIR>`：额外技能目录（可重复）。
- `--crew-workspace <DIR>`：指定工作区目录（默认 `current_dir()`）。
- `--crew-goal <TEXT>`：指定初始目标（也可由用户显式传入的 `--prompt` 提供）。

模型配置取自 `opts.llm_config()`（读取 `config.toml` 的 `[llm]`、预设与 `--provider` / `--llm-model` / `--llm-base-url` / `--agent-mode` 等通用覆盖项），**绝不硬编码 GPT/OpenAI，也不要求 ChatGPT/Skydive 账号**；欢迎横幅只打印 provider、model、base_url、模式，绝不打印 API Key。

### 8.2 交互循环与实时控制命令表

控制台使用 `tokio::select!` 同时监听四路事件：`stdin` 行输入、orchestrator `broadcast` 事件、2 秒状态 tick、`Ctrl+C`。

- `tool` 类高频工具事件按 2 秒节流打印摘要，其它关键事件（`run_started`、`plan_ready`、`planner_fallback`、`task_status`、`verdict`、`steer`、`pause`、`resume`、`stop`、`run_finished`、`error` 等）实时打印。
- 每 2 秒 tick 把最新 `status()` 以 best-effort 方式原子写入 `default_state_dir()/crew/last_status.json`（Windows 为 `%LOCALAPPDATA%\landdive\crew\last_status.json`），写失败忽略不影响运行。
- **非 TTY 管道行为**：stdin 读到 EOF 时会自动 `orchestrator.stop()` 并返回退出码 0（若尚在初始目标询问阶段，直接提示 EOF 退出、不启动任务），方便 `printf ... | landdive crew` 做自动化冒烟，绝不卡死或 panic。

| 输入示例 | 解析结果 | 行为 |
|---|---|---|
| `暂停` / `先停一下` / `/pause` / `pause` | `Pause` | 立即 `pause()`，整体状态变 `Paused` |
| `继续` / `恢复` / `接着干` / `/resume` / `resume` | `Resume` | 立即 `resume()` 唤醒暂停中的任务 |
| `停止` / `急停` / `全部停止` / `/stop` / `stop` | `Stop` | 立即 `stop()`，取消令牌打断在途 HTTP 并终止子进程树，非终态任务转 `Cancelled` |
| `进度` / `汇报进度` / `/status` / `status` | `Status` | 不改变任务状态，写入一条 `status` 摘要事件 |
| `@开发 先修空指针` / `@builder ...` / `@审查` / `@验收` / `@治理` / `@规划` / `@调研` | `Targeted` | 写入目标 bot 的 mailbox（bot 未运行则保留到下次启动消费）；中文别名亦支持英文 id 大小写不敏感匹配 |
| 任意其它文本（如 `优先保证向后兼容`） | `Steer` | 写入共享 steering 队列（每个运行中 bot 在 `drain_steering` 各收到一次），并记入后续任务 prompt 的纠偏方向 |
| `/quit` / `/exit` / `退出程序` | 控制台本地命令 | `stop()` 并优雅退出进程（退出码 0）；若当前轮已终态且输入新目标文本，则自动开启新一轮工程任务 |

---

## 9. 安全边界汇总

1. **不写 `.git`、不外发推送**：写文件工具明确拒绝工作区根目录与 `.git` 路径；Shell 护栏拦截 `git push`、`git reset --hard`、`git clean -fd` 等危险或外发命令，禁止自动执行（`git push` 必须由用户亲自发起）。
2. **Guide / DryRun 禁写**：`ctx.mode != AgentMode::Drive` 时 `write_file` 一律拒绝真实写入，仅返回预览/计划提示；企业策略锁强制覆盖 `CrewConfig.mode` 与 `base_llm`。
3. **急停停子进程树、不动外部进程**：`stop()` 取消根令牌并终止 Crew 自己派生的命令子进程树；同时护栏禁止编排器调用 `taskkill` 强杀外部进程。
4. **敏感文件禁读**：`is_sensitive_file_path` 拦截私钥、凭据、`.env` 等敏感文件读取；API Key 不进入事件流、MCP 返回或审计日志。
5. **权限最小化**：默认 6 个角色中只有 `builder` 拥有 `write_files` 权限；任何 bot 写入都必须持有对应文件的 `FileLockTable` 写锁且位于任务 `write_scope` 内。

## 10. 设置窗口「工程团队」面板与桌面会话实时控制（GUI）

在原生悬浮条（`landdive --bar`）打开完整设置窗口（920×520），左侧导航「模型与规划」组新增第 3 项 **工程团队**：

1. **桌面会话实时控制（Skydive 式）**：
   - 动作速度档位 `Deliberate / Balanced / Fast` 与模型推理速度解耦，切换后无需重连会话立即下发 `ControlCommand::SetActionSpeed`。
   - 提供「暂停」「继续」「停止当前任务（保持连接）」按钮，直接驱动当前桌面 Agent 会话（内部对应 `ControlCommand::Pause` / `Resume` / `StopGoal`）。
   - 「用户键鼠优先」开关对应 `physical_input_priority`：开启时 Windows 低级钩子监听非注入（非 agent 合成）的物理键盘/鼠标活动，用户移动鼠标或按键即可让 Agent 暂停派发输入动作，用户停下后自动恢复（新开桌面会话生效）。
   - 全局双按 `Esc` 急停与单击 `Esc` 透传语义保持不变。
2. **多机器人工程团队**：配置 workspace、额外 `SKILL.md` 技能目录（默认预填已安装的 `mstack` / `pstack` 包目录）、可选模型覆盖与工程目标，一键启动 6 机器人团队；支持运行中「暂停 / 继续 / 急停 Crew / 刷新状态」、离线「扫描技能」预览。
3. **实时对话与进度**：直接在面板输入中文或英文纠偏指令（也支持 `@builder ...` / `@审查 ...` 定向发给指定机器人、`暂停` / `继续` / `进度`）实时调整工程团队方向；状态区每 0.5 秒自动刷新，严格区分 `Completed`（绿色，全部通过）与 `CompletedWithIssues`（琥珀色提示「完成但有待补验/未通过项」）。

## 11. 更新日志（v0.17.0 本次增量）

- 新增 `src/crew/` 多机器人工程编排器（6 个默认角色、任务 DAG、`SKILL.md` 标准技能加载、可写范围文件锁、越界哈希检测、编排器亲自跑脚本验收、独立 reviewer 审查、`Unverified`/`NotVerified` 绝不判通过、实时插话转向与暂停/继续/急停）。
- 桌面会话新增物理用户键鼠优先让权（`WH_MOUSE_LL` + `WH_KEYBOARD_LL` 过滤注入输入）、非破坏性 `Pause`/`Resume`/`StopGoal` 与解耦的 `ActionSpeed` 动作速度档位。
- MCP Server 扩展为 13 工具（新增 `crew_start` / `crew_status` / `crew_steer` / `crew_control` / `crew_skills`）；CLI 新增 `landdive crew` 实时对话控制台与 `landdive crew skills` 离线技能列表。
