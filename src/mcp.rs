//! Model Context Protocol (MCP) JSON-RPC 2.0 server over newline-delimited stdio.
//!
//! Exposes Landdive's native Windows desktop perception, click-through ink overlay,
//! and safety-gated input execution to external agents (Claude Code, Codex, Cursor, etc.).
//!
//! Transport invariant: stdout carries strictly one compact JSON-RPC 2.0 message per line;
//! all diagnostic logs and incidental child/backend prints are redirected to stderr.

use std::{
    io::{self, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::{ExtendedColorType, RgbImage, codecs::jpeg::JpegEncoder};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};

use crate::{
    backend::{
        Backend, win_open,
        win_uia::{
            DEFAULT_MAX_ELEMENTS, ForegroundUiSnapshot, format_for_prompt,
            snapshot_foreground_with_capture,
        },
    },
    crew::{
        CrewConfig, CrewOrchestrator, CrewRunState, CrewStartRequest, CrewTask, SkillLibrary,
        global_slot,
    },
    frame::{FrameEncoding, RawPixelFormat, VideoFrame},
    llm::{
        AgentMode, LlmProviderKind,
        prompt::{AgentAction, translate_action},
        safety::check_dangerous,
        stream::mask_sensitive_rects,
    },
    options::{Mode, Options},
    policy::{EnterprisePolicy, load_active_policy, record_audit},
    protocol::Screen,
    skills::load_all_skills,
};

/// Supported MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

const JSONRPC_VERSION: &str = "2.0";
const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const MCP_JPEG_QUALITY: u8 = 80;

/// Write-capable desktop MCP tools blocked whenever enterprise policy locks
/// the runtime mode to read-only (`Guide`) or preview-only (`DryRun`).
const WRITE_TOOLS: &[&str] = &[
    "desktop_click",
    "desktop_type",
    "desktop_hotkey",
    "desktop_open",
    "crew_start",
];

/// Local mstack / pstack skill-pack directories under the user home that exist on disk.
/// Resolved via `USERPROFILE`/`HOME` (never hardcodes a username).
pub fn default_crew_skill_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut dirs = Vec::new();
    if let Some(home) = home {
        for pack in ["mstack", "pstack"] {
            let dir = home
                .join(".config")
                .join("landdive")
                .join("skill-packs")
                .join(pack)
                .join("skills");
            if dir.is_dir() {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Merge default mstack/pstack pack dirs with caller-supplied directories, deduplicating.
pub fn merge_crew_skill_dirs(extra: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = default_crew_skill_dirs();
    for dir in extra {
        if !out.contains(&dir) {
            out.push(dir);
        }
    }
    out
}

/// Stateful MCP stdio server holding lazily initialized desktop backend resources.
pub struct McpServer {
    opts: Options,
    backend: Option<Backend>,
    policy_override: Option<EnterprisePolicy>,
    crew: Option<CrewOrchestrator>,
    /// Unit tests run concurrently and must not observe another test's global crew handle.
    #[cfg(test)]
    isolate_global_crew: bool,
}

impl McpServer {
    pub fn new(opts: Options) -> Self {
        Self {
            opts,
            backend: None,
            policy_override: None,
            crew: None,
            #[cfg(test)]
            isolate_global_crew: false,
        }
    }

    #[cfg(test)]
    fn with_policy(opts: Options, policy: EnterprisePolicy) -> Self {
        Self {
            opts,
            backend: None,
            policy_override: Some(policy),
            crew: None,
            isolate_global_crew: true,
        }
    }

    fn active_policy(&self) -> EnterprisePolicy {
        self.policy_override
            .clone()
            .unwrap_or_else(load_active_policy)
    }

    async fn ensure_backend(&mut self) -> Result<&mut Backend> {
        if self.backend.is_none() {
            eprintln!("[MCP] Opening desktop backend (mode={:?})…", self.opts.mode);
            let backend = Backend::open(&self.opts).await?;
            self.backend = Some(backend);
        }
        Ok(self.backend.as_mut().expect("backend initialized"))
    }

    /// Release any held keys and clear temporary overlay state when shutting down.
    pub async fn shutdown(&mut self) {
        if let Some(mut backend) = self.backend.take()
            && let Err(e) = backend.reset().await
        {
            eprintln!("[MCP] Backend reset warning: {e:#}");
        }
    }

    /// Process one raw newline-delimited JSON-RPC 2.0 frame.
    ///
    /// Returns `Ok(None)` for valid notifications (messages without an `id`) and blank lines,
    /// or `Ok(Some(response))` for requests and protocol errors.
    pub async fn handle_line(&mut self, line: &str) -> Option<Value> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[MCP] Parse error: {e}");
                return Some(jsonrpc_error(
                    Value::Null,
                    ERR_PARSE,
                    format!("Parse error: {e}"),
                ));
            }
        };
        self.handle_message(msg).await
    }

    /// Dispatch a parsed JSON-RPC 2.0 request or notification object.
    pub async fn handle_message(&mut self, msg: Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(jsonrpc_error(
                Value::Null,
                ERR_INVALID_REQUEST,
                "Invalid Request: expected JSON object",
            ));
        };

        let id = obj.get("id").cloned();
        let is_notification = id.is_none();

        if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return if is_notification {
                None
            } else {
                Some(jsonrpc_error(
                    id.unwrap_or(Value::Null),
                    ERR_INVALID_REQUEST,
                    "Invalid Request: jsonrpc must be \"2.0\"",
                ))
            };
        }

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return if is_notification {
                None
            } else {
                Some(jsonrpc_error(
                    id.unwrap_or(Value::Null),
                    ERR_INVALID_REQUEST,
                    "Invalid Request: missing string method",
                ))
            };
        };

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "notifications/initialized" | "initialized" => {
                eprintln!("[MCP] Client initialized");
                if is_notification {
                    None
                } else {
                    Some(jsonrpc_ok(id.unwrap_or(Value::Null), json!({})))
                }
            }
            "notifications/cancelled" => {
                eprintln!("[MCP] Received cancellation notification");
                None
            }
            "initialize" => {
                let result = json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "landdive",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                });
                if is_notification {
                    None
                } else {
                    Some(jsonrpc_ok(id.unwrap_or(Value::Null), result))
                }
            }
            "ping" => {
                if is_notification {
                    None
                } else {
                    Some(jsonrpc_ok(id.unwrap_or(Value::Null), json!({})))
                }
            }
            "tools/list" => {
                if is_notification {
                    None
                } else {
                    Some(jsonrpc_ok(
                        id.unwrap_or(Value::Null),
                        json!({ "tools": tool_definitions() }),
                    ))
                }
            }
            "tools/call" => {
                let response_id = id.unwrap_or(Value::Null);
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return if is_notification {
                        None
                    } else {
                        Some(jsonrpc_error(
                            response_id,
                            ERR_INVALID_PARAMS,
                            "Invalid params: missing tool name",
                        ))
                    };
                };
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !args.is_object() {
                    return if is_notification {
                        None
                    } else {
                        Some(jsonrpc_error(
                            response_id,
                            ERR_INVALID_PARAMS,
                            "Invalid params: tool arguments must be a JSON object",
                        ))
                    };
                }
                let result = match self.call_tool(name, &args).await {
                    Ok(call_result) => jsonrpc_ok(response_id, call_result),
                    Err(ToolDispatchError::UnknownTool(tool)) => jsonrpc_error(
                        response_id,
                        ERR_INVALID_PARAMS,
                        format!("Unknown tool: {tool}"),
                    ),
                };
                if is_notification { None } else { Some(result) }
            }
            other => {
                eprintln!("[MCP] Unknown method: {other}");
                if is_notification {
                    None
                } else {
                    Some(jsonrpc_error(
                        id.unwrap_or(Value::Null),
                        ERR_METHOD_NOT_FOUND,
                        format!("Method not found: {other}"),
                    ))
                }
            }
        }
    }

    async fn call_tool(
        &mut self,
        name: &str,
        args: &Value,
    ) -> std::result::Result<Value, ToolDispatchError> {
        let policy = self.active_policy();
        let audit_target = summarize_tool_target(name, args);

        if policy.disable_mcp {
            let msg = "组织安全策略已禁用 MCP 桌面控制通道";
            record_audit("mcp", name, &audit_target, false, msg);
            return Ok(tool_error(msg));
        }

        if matches!(
            policy.force_agent_mode,
            Some(AgentMode::Guide | AgentMode::DryRun)
        ) && WRITE_TOOLS.contains(&name)
        {
            let mode_label = policy
                .force_agent_mode
                .map_or("只读模式", AgentMode::label);
            let msg = format!(
                "组织安全策略已锁定运行模式为 {mode_label}，已拦截 MCP 写操作工具 `{name}`"
            );
            record_audit("mcp", name, &audit_target, false, &msg);
            return Ok(tool_error(msg));
        }

        if !matches!(
            name,
            "desktop_observe" | "desktop_click" | "desktop_type" | "desktop_hotkey"
                | "desktop_open" | "desktop_ink_annotate" | "desktop_ink_clear" | "desktop_list_skills"
                | "crew_start" | "crew_status" | "crew_steer" | "crew_control" | "crew_skills"
        ) {
            record_audit("mcp", name, &audit_target, false, "unknown tool");
            return Err(ToolDispatchError::UnknownTool(name.to_owned()));
        }
        let timeout_dur = mcp_tool_timeout(name);
        let fut = async {
            match name {
                "desktop_observe" => self.tool_desktop_observe(args, &policy).await,
                "desktop_click" => self.tool_desktop_click(args).await,
                "desktop_type" => self.tool_desktop_type(args).await,
                "desktop_hotkey" => self.tool_desktop_hotkey(args).await,
                "desktop_open" => self.tool_desktop_open(args).await,
                "desktop_ink_annotate" => self.tool_desktop_ink_annotate(args).await,
                "desktop_ink_clear" => self.tool_desktop_ink_clear().await,
                "desktop_list_skills" => tool_desktop_list_skills(args),
                "crew_start" => self.tool_crew_start(args, &policy).await,
                "crew_status" => self.tool_crew_status(args).await,
                "crew_steer" => self.tool_crew_steer(args),
                "crew_control" => self.tool_crew_control(args),
                "crew_skills" => self.tool_crew_skills(args),
                _ => unreachable!(),
            }
        };
        let response = match tokio::time::timeout(timeout_dur, fut).await {
            Ok(value) => value,
            Err(_) => {
                let msg = format!(
                    "MCP 工具 `{name}` 执行超时（{} 秒内未响应），已安全中止本次调用，请稍后重试",
                    timeout_dur.as_secs()
                );
                record_audit("mcp", name, &audit_target, false, &msg);
                return Ok(tool_error(msg));
            }
        };

        let approved = !response
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let detail = extract_tool_summary(&response);
        record_audit("mcp", name, &audit_target, approved, &detail);
        Ok(response)
    }

    async fn tool_desktop_observe(&mut self, args: &Value, policy: &EnterprisePolicy) -> Value {
        let include_uia = args
            .get("include_uia")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_elements = args
            .get("max_elements")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 200))
            .unwrap_or(DEFAULT_MAX_ELEMENTS);

        let mode = self.opts.mode;
        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };

        let screen = backend.screen;
        let ((origin_x, origin_y), (cap_w, cap_h)) = backend.capture.live_geometry();

        // Always inspect foreground Windows UIA on Windows desktop mode so sensitive apps
        // and password boxes are detected before any screenshot leaves the host.
        let snapshot = if mode == Mode::Windows {
            snapshot_foreground_with_capture(
                screen.width,
                screen.height,
                origin_x,
                origin_y,
                cap_w,
                cap_h,
                max_elements,
            )
            .await
        } else {
            None
        };

        if let Some(snap) = snapshot.as_ref()
            && (snap.is_sensitive_app || policy.is_extra_sensitive_process(&snap.process_name))
        {
            return sensitive_app_response(snap);
        }

        let frame = match backend.capture.frame(FrameEncoding::NativeRaw).await {
            Ok(f) => f,
            Err(e) => return tool_error(format!("Screen capture failed: {e:#}")),
        };
        let rgb = match video_frame_to_rgb(frame) {
            Ok(img) => img,
            Err(e) => return tool_error(format!("Failed to decode captured frame: {e:#}")),
        };

        match render_observed_response(
            rgb,
            screen,
            (origin_x, origin_y),
            (cap_w, cap_h),
            snapshot.as_ref(),
            include_uia,
        ) {
            Ok(val) => val,
            Err(e) => tool_error(format!("Failed to prepare observed frame: {e:#}")),
        }
    }

    async fn tool_desktop_click(&mut self, args: &Value) -> Value {
        let Some(x) = json_finite_nonneg_f64(&args["x"]) else {
            return tool_error("Invalid parameter `x`: expected non-negative finite number");
        };
        let Some(y) = json_finite_nonneg_f64(&args["y"]) else {
            return tool_error("Invalid parameter `y`: expected non-negative finite number");
        };
        let button = match args.get("button") {
            None | Some(Value::Null) => "left".to_owned(),
            Some(v) => match v.as_str().map(|s| s.trim().to_ascii_lowercase()) {
                Some(b) if matches!(b.as_str(), "left" | "right" | "middle") => b,
                _ => {
                    return tool_error(
                        "Invalid parameter `button`: expected \"left\", \"right\", or \"middle\"",
                    );
                }
            },
        };
        let count = match args.get("count") {
            None | Some(Value::Null) => 1u64,
            Some(v) => match v.as_u64() {
                Some(c) if (1..=3).contains(&c) => c,
                _ => return tool_error("Invalid parameter `count`: expected integer in 1..=3"),
            },
        };
        let hint = args.get("reason").and_then(Value::as_str).unwrap_or("");
        if let Some(reason_needed) = mcp_untasked_pixel_needs_confirm("desktop_click", args) {
            return tool_error(format!(
                "Confirmation required: {reason_needed}。请在参数中附带明确的 `reason`（经用户确认的操作目的）后重试。"
            ));
        }

        let cmd = json!({
            "type": "computer.click",
            "x": x.round() as i64,
            "y": y.round() as i64,
            "button": button,
            "count": count,
        });

        if let Some((title, detail)) = check_dangerous(&cmd, hint) {
            return tool_error(format!(
                "Safety gate blocked dangerous click: {title} — {detail}"
            ));
        }

        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };
        match backend.execute(&cmd).await {
            Ok(()) => tool_ok(format!(
                "Clicked {button} x{count} at ({}, {})",
                x.round() as i64,
                y.round() as i64
            )),
            Err(e) => tool_error(format!("desktop_click failed: {e:#}")),
        }
    }

    async fn tool_desktop_type(&mut self, args: &Value) -> Value {
        let Some(text) = args.get("text").and_then(Value::as_str) else {
            return tool_error("Invalid parameter `text`: expected string");
        };
        if text.is_empty() {
            return tool_error("Invalid parameter `text`: must not be empty");
        }

        let cmd = json!({
            "type": "computer.text",
            "text": text,
        });

        if let Some((title, detail)) = check_dangerous(&cmd, "") {
            return tool_error(format!(
                "Safety gate blocked dangerous text input: {title} — {detail}"
            ));
        }

        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };
        match backend.execute(&cmd).await {
            Ok(()) => tool_ok(format!("Typed {} character(s)", text.chars().count())),
            Err(e) => tool_error(format!("desktop_type failed: {e:#}")),
        }
    }

    async fn tool_desktop_hotkey(&mut self, args: &Value) -> Value {
        let Some(raw_keys) = args.get("keys").and_then(Value::as_array) else {
            return tool_error("Invalid parameter `keys`: expected non-empty array of key strings");
        };
        let mut keys = Vec::with_capacity(raw_keys.len());
        for item in raw_keys {
            let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return tool_error(
                    "Invalid parameter `keys`: every element must be a non-empty string",
                );
            };
            keys.push(s.to_owned());
        }
        if keys.is_empty() {
            return tool_error("Invalid parameter `keys`: must contain at least one key");
        }

        let cmd = json!({
            "type": "computer.hotkey",
            "keys": keys,
        });

        if let Some((title, detail)) = check_dangerous(&cmd, "") {
            return tool_error(format!(
                "Safety gate blocked dangerous hotkey: {title} — {detail}"
            ));
        }

        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };
        match backend.execute(&cmd).await {
            Ok(()) => tool_ok(format!("Pressed hotkey: {}", keys.join("+"))),
            Err(e) => tool_error(format!("desktop_hotkey failed: {e:#}")),
        }
    }

    async fn tool_desktop_open(&mut self, args: &Value) -> Value {
        let Some(target) = args
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_error("Invalid parameter `target`: expected non-empty string");
        };

        let cmd = json!({
            "type": "computer.open",
            "target": target,
        });

        if let Some((title, detail)) = check_dangerous(&cmd, "") {
            return tool_error(format!(
                "Safety gate blocked dangerous open target: {title} — {detail}"
            ));
        }

        if let Err(e) = win_open::validate_target(target) {
            return tool_error(format!("Blocked open target by allowlist policy: {e:#}"));
        }

        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };
        match backend.execute(&cmd).await {
            Ok(()) => tool_ok(format!("Opened target: {target}")),
            Err(e) => tool_error(format!("desktop_open failed: {e:#}")),
        }
    }

    async fn tool_desktop_ink_annotate(&mut self, args: &Value) -> Value {
        let action = match parse_ink_annotate_action(args) {
            Ok(a) => a,
            Err(msg) => return tool_error(msg),
        };

        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };
        let Some(renderer) = backend.renderer.as_ref() else {
            return tool_error("Click-through ink overlay is unavailable on this session");
        };

        let cmds = translate_action(&action, backend.screen, 1.0, 1.0);
        if cmds.is_empty() {
            return tool_error("Annotation produced no ink commands");
        }
        for cmd in &cmds {
            if let Err(e) = renderer.apply(cmd).await {
                return tool_error(format!("Failed to render ink annotation: {e:#}"));
            }
        }
        tool_ok(format!(
            "Rendered {} ink command(s) on click-through overlay",
            cmds.len()
        ))
    }

    async fn tool_desktop_ink_clear(&mut self) -> Value {
        let backend = match self.ensure_backend().await {
            Ok(b) => b,
            Err(e) => return tool_error(format!("Failed to open desktop backend: {e:#}")),
        };
        let Some(renderer) = backend.renderer.as_ref() else {
            return tool_error("Click-through ink overlay is unavailable on this session");
        };
        match renderer.apply(&json!({ "type": "annotations.clear" })).await {
            Ok(_) => tool_ok("Cleared click-through ink overlay"),
            Err(e) => tool_error(format!("Failed to clear ink overlay: {e:#}")),
        }
    }

    fn find_crew_handle(&self) -> Option<CrewOrchestrator> {
        if self.crew.is_some() {
            return self.crew.clone();
        }
        #[cfg(test)]
        if self.isolate_global_crew {
            return None;
        }
        global_slot()
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().cloned())
    }

    async fn tool_crew_start(&mut self, args: &Value, policy: &EnterprisePolicy) -> Value {
        let goal = args
            .get("goal")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let tasks: Vec<CrewTask> = match args.get("tasks").filter(|v| !v.is_null()) {
            Some(v) => {
                if !v.is_array() {
                    return tool_error("参数错误：`tasks` 必须是任务卡 JSON 对象数组");
                }
                match serde_json::from_value::<Vec<CrewTask>>(v.clone()) {
                    Ok(tasks) => tasks,
                    Err(e) => return tool_error(format!("参数 `tasks` 任务卡 JSON 解析失败：{e}")),
                }
            }
            None => Vec::new(),
        };
        if goal.is_empty() && tasks.is_empty() {
            return tool_error(
                "参数错误：`goal`（非空目标文本）与 `tasks`（任务卡数组）至少提供一个",
            );
        }

        if let Some(existing) = self.find_crew_handle()
            && matches!(
                existing.status().state,
                CrewRunState::Running | CrewRunState::Paused
            )
        {
            if args.get("replace").and_then(Value::as_bool).unwrap_or(false) {
                existing.stop();
            } else {
                return tool_error(
                    "已有正在运行的工程 Crew，请先调用 crew_control(action=\"stop\") 停止或等待完成，或传 replace=true 替换",
                );
            }
        }

        let workspace = args
            .get("workspace")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let mut base_llm = self.opts.llm_config();
        if let Some(provider) = args
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            match LlmProviderKind::parse_loose(provider) {
                Some(kind) => base_llm.set_provider(kind),
                None => {
                    return tool_error(format!(
                        "参数 `provider` 无法识别：`{provider}`（支持 openai-compatible / anthropic / gemini / skydive 或常见厂商别名）"
                    ));
                }
            }
        }
        if let Some(base_url) = args
            .get("base_url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            base_llm.base_url = base_url.to_owned();
        }
        if let Some(model) = args
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            base_llm.model = model.to_owned();
        }
        let mut mode = base_llm.agent_mode;
        if let Some(raw_mode) = args.get("mode").and_then(Value::as_str) {
            mode = match raw_mode.trim() {
                "drive" => AgentMode::Drive,
                "guide" => AgentMode::Guide,
                "dry-run" | "dry_run" | "dryrun" => AgentMode::DryRun,
                other => {
                    return tool_error(format!(
                        "参数 `mode` 仅支持 \"drive\" / \"guide\" / \"dry-run\"，收到 `{other}`"
                    ));
                }
            };
        }
        if let Some(forced) = policy.force_agent_mode {
            mode = forced;
        }
        base_llm.agent_mode = mode;

        let mut extra_skill_dirs = Vec::new();
        if let Some(arr) = args.get("extra_skill_dirs").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    extra_skill_dirs.push(PathBuf::from(s));
                }
            }
        }

        let crew_cfg = CrewConfig {
            workspace: workspace.clone(),
            extra_skill_dirs: merge_crew_skill_dirs(extra_skill_dirs),
            mode,
            ..Default::default()
        };
        let orch = match CrewOrchestrator::new(base_llm, crew_cfg) {
            Ok(o) => o,
            Err(e) => return tool_error(format!("创建工程 Crew 失败：{e:#}")),
        };
        let req = CrewStartRequest { goal: goal.clone(), tasks };
        if let Err(e) = orch.start(req) {
            return tool_error(format!("启动工程 Crew 失败：{e}"));
        }
        let state = orch.status().state;
        self.crew = Some(orch.clone());
        if let Ok(mut slot) = global_slot().lock() {
            *slot = Some(orch);
        }

        tool_ok(
            json!({
                "started": true,
                "state": state,
                "goal": goal,
                "workspace": workspace.display().to_string(),
                "mode": mode.short_label(),
                "message": "已启动，可用 crew_status 查看进度、crew_steer 实时插话",
            })
            .to_string(),
        )
    }

    async fn tool_crew_status(&self, args: &Value) -> Value {
        let Some(orch) = self.find_crew_handle() else {
            return tool_ok(
                json!({
                    "state": "Idle",
                    "tasks": [],
                    "recent_events": [],
                    "message": "尚未启动工程 Crew",
                })
                .to_string(),
            );
        };

        let wait_secs = args
            .get("wait_secs")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(0.0)
            .min(5.0);
        if wait_secs > 0.0 {
            let initial = orch.status();
            let initial_state = initial.state;
            let initial_progress: Vec<_> = initial
                .tasks
                .iter()
                .map(|t| (t.id.clone(), t.status))
                .collect();
            let initial_events = initial.recent_events.len();
            let dur = std::time::Duration::from_secs_f64(wait_secs);
            let _ = tokio::time::timeout(dur, async {
                loop {
                    let cur = orch.status();
                    let progress: Vec<_> = cur
                        .tasks
                        .iter()
                        .map(|t| (t.id.clone(), t.status))
                        .collect();
                    let terminal = matches!(
                        cur.state,
                        CrewRunState::Completed
                            | CrewRunState::CompletedWithIssues
                            | CrewRunState::Stopped
                    );
                    if terminal
                        || cur.state != initial_state
                        || progress != initial_progress
                        || cur.recent_events.len() != initial_events
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            })
            .await;
        }

        let status = orch.status();
        match serde_json::to_value(status) {
            Ok(v) => tool_ok(v.to_string()),
            Err(e) => tool_error(format!("序列化 Crew 状态失败：{e}")),
        }
    }

    fn tool_crew_steer(&self, args: &Value) -> Value {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            return tool_error("参数错误：`text` 必须是非空字符串");
        }
        let Some(orch) = self.find_crew_handle() else {
            return tool_ok(
                json!({
                    "ok": false,
                    "status_state": CrewRunState::Idle,
                    "message": "当前没有运行中的 Crew",
                })
                .to_string(),
            );
        };
        match orch.steer(text) {
            Ok(()) => tool_ok(
                json!({
                    "ok": true,
                    "status_state": orch.status().state,
                    "message": format!("已执行指令：{}", truncate_chars(text, 80)),
                })
                .to_string(),
            ),
            Err(e) => tool_ok(
                json!({
                    "ok": false,
                    "status_state": orch.status().state,
                    "message": e,
                })
                .to_string(),
            ),
        }
    }

    fn tool_crew_control(&self, args: &Value) -> Value {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        if !matches!(action, "pause" | "resume" | "stop") {
            return tool_error("参数错误：`action` 必须是 \"pause\" / \"resume\" / \"stop\"");
        }
        let Some(orch) = self.find_crew_handle() else {
            return tool_ok(json!({ "ok": false, "message": "当前没有运行中的 Crew" }).to_string());
        };
        let message = match action {
            "pause" => {
                orch.pause();
                "已暂停工程 Crew"
            }
            "resume" => {
                orch.resume();
                "已继续工程 Crew"
            }
            _ => {
                orch.stop();
                "已停止工程 Crew"
            }
        };
        tool_ok(
            json!({
                "ok": true,
                "action": action,
                "state": orch.status().state,
                "message": message,
            })
            .to_string(),
        )
    }

    fn tool_crew_skills(&self, args: &Value) -> Value {
        let workspace = args
            .get("workspace")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut extra = Vec::new();
        if let Some(arr) = args.get("extra_dirs").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    extra.push(PathBuf::from(s));
                }
            }
        }
        let extra_dirs = merge_crew_skill_dirs(extra);
        let lib = SkillLibrary::discover(&workspace, &extra_dirs, true);
        let skills = match args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(q) => lib.find(q),
            None => lib.list(),
        };
        let items: Vec<Value> = skills
            .into_iter()
            .map(|s| {
                let source = if s.builtin {
                    "builtin".to_owned()
                } else {
                    s.dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "unknown".to_owned())
                };
                json!({
                    "id": s.id,
                    "name": s.name,
                    "description": truncate_chars(&s.description, 200),
                    "builtin": s.builtin,
                    "source": source,
                    "dir": s.dir.map(|p| p.display().to_string()),
                })
            })
            .collect();
        tool_ok(json!({ "count": items.len(), "skills": items }).to_string())
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

fn tool_desktop_list_skills(args: &Value) -> Value {
    let tag_filter = match args.get("tag") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_lowercase())
                }
            }
            None => return tool_error("Invalid parameter `tag`: expected string"),
        },
    };
    let query_filter = match args.get("query") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_lowercase())
                }
            }
            None => return tool_error("Invalid parameter `query`: expected string"),
        },
    };

    let items: Vec<Value> = load_all_skills()
        .into_iter()
        .filter(|skill| {
            if let Some(tag) = tag_filter.as_deref() {
                let tag_match = skill.mode.to_lowercase() == tag
                    || skill.tags.iter().any(|t| t.to_lowercase() == tag);
                if !tag_match {
                    return false;
                }
            }
            if let Some(query) = query_filter.as_deref() {
                let in_core = skill.id.to_lowercase().contains(query)
                    || skill.name.to_lowercase().contains(query)
                    || skill.description.to_lowercase().contains(query)
                    || skill.prompt.to_lowercase().contains(query)
                    || skill.mode.to_lowercase().contains(query);
                let in_tags = skill.tags.iter().any(|t| t.to_lowercase().contains(query));
                if !in_core && !in_tags {
                    return false;
                }
            }
            true
        })
        .map(|skill| {
            json!({
                "id": skill.id,
                "name": skill.name,
                "mode": skill.mode,
                "description": skill.description,
                "prompt": skill.prompt,
                "tags": skill.tags,
                "builtin": skill.builtin,
                "verified": skill.verified,
            })
        })
        .collect();

    let payload = json!({
        "count": items.len(),
        "skills": items,
    });
    tool_ok(payload.to_string())
}

fn summarize_tool_target(name: &str, args: &Value) -> String {
    match name {
        "desktop_click" => format!(
            "({}, {}) button={}",
            args.get("x")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .round() as i64,
            args.get("y")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .round() as i64,
            args.get("button").and_then(Value::as_str).unwrap_or("left"),
        ),
        "desktop_type" => {
            let chars = args
                .get("text")
                .and_then(Value::as_str)
                .map_or(0, |s| s.chars().count());
            format!("text_chars={chars}")
        }
        "desktop_hotkey" => args
            .get("keys")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .unwrap_or_default(),
        "desktop_open" => args
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "desktop_ink_annotate" => args
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("ink")
            .to_owned(),
        "desktop_list_skills" => {
            let tag = args.get("tag").and_then(Value::as_str).unwrap_or("");
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            format!("tag={tag} query={query}")
        }
        "crew_start" => {
            let goal = args.get("goal").and_then(Value::as_str).unwrap_or("");
            format!("goal={}...", truncate_chars(goal, 40))
        }
        "crew_steer" => {
            let chars = args
                .get("text")
                .and_then(Value::as_str)
                .map_or(0, |s| s.chars().count());
            format!("text_chars={chars}")
        }
        "crew_control" => args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        "crew_skills" => format!(
            "query={}",
            args.get("query").and_then(Value::as_str).unwrap_or("")
        ),
        "crew_status" => format!(
            "wait_secs={}",
            args.get("wait_secs").and_then(Value::as_f64).unwrap_or(0.0)
        ),
        _ => "desktop".to_owned(),
    }
}

fn extract_tool_summary(response: &Value) -> String {
    let text = response
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find_map(|item| item.get("text").and_then(Value::as_str))
        })
        .unwrap_or("");
    let mut chars = text.chars();
    let preview: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

enum ToolDispatchError {
    UnknownTool(String),
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_ok(text: impl Into<String>) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": text.into(),
            }
        ],
        "isError": false,
    })
}

/// Pure pixel operations in an untasked direct MCP context require either an
/// explicit human-approved `reason` or a concrete UIA element target.
fn mcp_untasked_pixel_needs_confirm(tool: &str, args: &Value) -> Option<&'static str> {
    if !matches!(tool, "desktop_click" | "desktop_drag" | "desktop_mouse_up") {
        return None;
    }
    let has_reason = args
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|r| !r.trim().is_empty());
    let has_uia_target = ["element_index", "uia_index", "element"]
        .iter()
        .any(|k| args.get(*k).is_some_and(|v| !v.is_null()));
    if has_reason || has_uia_target {
        None
    } else {
        Some("无任务上下文且未说明操作目的（reason）或未指定 UIA 元素的直连像素操作需先获得用户确认")
    }
}

fn mcp_tool_timeout(tool: &str) -> std::time::Duration {
    if tool == "desktop_observe" {
        std::time::Duration::from_secs(10)
    } else {
        std::time::Duration::from_secs(15)
    }
}

fn tool_error(text: impl Into<String>) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": text.into(),
            }
        ],
        "isError": true,
    })
}

fn sensitive_app_response(snapshot: &ForegroundUiSnapshot) -> Value {
    let app = if snapshot.process_name.trim().is_empty() {
        "sensitive application"
    } else {
        snapshot.process_name.trim()
    };
    json!({
        "content": [
            {
                "type": "text",
                "text": format!(
                    "Privacy protection active: foreground window belongs to sensitive security/password manager `{app}`. Screenshot capture and UI element export were skipped. Ask the user to switch away from the sensitive application before observing again."
                )
            }
        ],
        "isError": false,
    })
}

fn json_finite_nonneg_f64(val: &Value) -> Option<f64> {
    val.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}

fn parse_ink_annotate_action(args: &Value) -> std::result::Result<AgentAction, String> {
    let kind = args
        .get("kind")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| {
            "Invalid parameter `kind`: expected \"box\", \"circle\", \"arrow\", or \"text\""
                .to_owned()
        })?;
    let x = json_finite_nonneg_f64(&args["x"])
        .ok_or_else(|| "Invalid parameter `x`: expected non-negative finite number".to_owned())?;
    let y = json_finite_nonneg_f64(&args["y"])
        .ok_or_else(|| "Invalid parameter `y`: expected non-negative finite number".to_owned())?;
    let optional_text = args
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let optional_color = args
        .get("color")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    match kind.as_str() {
        "box" => {
            let (bx, by, w, h) = if let (Some(x2), Some(y2)) = (
                json_finite_nonneg_f64(&args["x2"]),
                json_finite_nonneg_f64(&args["y2"]),
            ) {
                (x.min(x2), y.min(y2), (x2 - x).abs(), (y2 - y).abs())
            } else if let (Some(w), Some(h)) = (
                json_finite_nonneg_f64(&args["width"])
                    .or_else(|| json_finite_nonneg_f64(&args["w"])),
                json_finite_nonneg_f64(&args["height"])
                    .or_else(|| json_finite_nonneg_f64(&args["h"])),
            ) {
                (x, y, w, h)
            } else {
                return Err(
                    "Invalid parameters for `box`: provide (`x2`, `y2`) or (`width`, `height`)"
                        .to_owned(),
                );
            };
            Ok(AgentAction::InkBox {
                x: bx,
                y: by,
                w: w.max(4.0),
                h: h.max(4.0),
                color: optional_color.unwrap_or_else(|| "cyan".to_owned()),
                label: optional_text,
            })
        }
        "circle" => {
            let radius = match args.get("radius") {
                None | Some(Value::Null) => 36.0,
                Some(v) => v
                    .as_f64()
                    .filter(|r| r.is_finite() && *r > 0.0)
                    .ok_or_else(|| {
                        "Invalid parameter `radius`: expected positive finite number".to_owned()
                    })?,
            };
            Ok(AgentAction::InkCircle {
                x,
                y,
                radius,
                color: optional_color.unwrap_or_else(|| "yellow".to_owned()),
                label: optional_text,
            })
        }
        "arrow" => {
            let x2 = json_finite_nonneg_f64(&args["x2"]).ok_or_else(|| {
                "Invalid parameter `x2`: required non-negative finite number for `arrow`".to_owned()
            })?;
            let y2 = json_finite_nonneg_f64(&args["y2"]).ok_or_else(|| {
                "Invalid parameter `y2`: required non-negative finite number for `arrow`".to_owned()
            })?;
            Ok(AgentAction::InkArrow {
                from_x: x,
                from_y: y,
                to_x: x2,
                to_y: y2,
                color: optional_color.unwrap_or_else(|| "green".to_owned()),
                label: optional_text,
            })
        }
        "text" => {
            let text = optional_text.ok_or_else(|| {
                "Invalid parameter `text`: non-empty string required for `text` annotation"
                    .to_owned()
            })?;
            let size = args
                .get("size")
                .and_then(Value::as_f64)
                .filter(|s| s.is_finite() && *s > 0.0);
            Ok(AgentAction::InkText {
                x,
                y,
                text,
                color: optional_color.unwrap_or_else(|| "cyan".to_owned()),
                size,
            })
        }
        other => Err(format!(
            "Unsupported annotation kind `{other}`: expected \"box\", \"circle\", \"arrow\", or \"text\""
        )),
    }
}

/// Convert `screen`-coordinate sensitive rectangles `(left, top, right, bottom)` into image pixel
/// coordinates for [`mask_sensitive_rects`], rounding outward to avoid leaking border pixels.
fn map_sensitive_rects_to_image(
    rects: &[(i32, i32, i32, i32)],
    screen: Screen,
    img_w: u32,
    img_h: u32,
) -> Vec<(u32, u32, u32, u32)> {
    if rects.is_empty() || img_w == 0 || img_h == 0 || screen.width == 0 || screen.height == 0 {
        return Vec::new();
    }
    let sx = f64::from(img_w) / f64::from(screen.width);
    let sy = f64::from(img_h) / f64::from(screen.height);
    let mut out = Vec::with_capacity(rects.len());
    for &(x1, y1, x2, y2) in rects {
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        let left = ((f64::from(x1) * sx).floor().max(0.0) as u32).min(img_w);
        let top = ((f64::from(y1) * sy).floor().max(0.0) as u32).min(img_h);
        let mut right = ((f64::from(x2) * sx).ceil().max(0.0) as u32).min(img_w);
        let mut bottom = ((f64::from(y2) * sy).ceil().max(0.0) as u32).min(img_h);
        if right == left && left < img_w {
            right = left + 1;
        }
        if bottom == top && top < img_h {
            bottom = top + 1;
        }
        if right > left && bottom > top {
            out.push((left, top, right, bottom));
        }
    }
    out
}

fn render_observed_response(
    mut rgb: RgbImage,
    screen: Screen,
    origin: (i32, i32),
    capture_dims: (u32, u32),
    snapshot: Option<&ForegroundUiSnapshot>,
    include_uia: bool,
) -> Result<Value> {
    if let Some(snap) = snapshot
        && snap.is_sensitive_app
    {
        return Ok(sensitive_app_response(snap));
    }

    let (img_w, img_h) = rgb.dimensions();
    let masked_count = if let Some(snap) = snapshot
        && !snap.sensitive_rects.is_empty()
    {
        let mapped = map_sensitive_rects_to_image(&snap.sensitive_rects, screen, img_w, img_h);
        let count = mapped.len();
        mask_sensitive_rects(&mut rgb, &mapped);
        count
    } else {
        0
    };

    let mut jpeg = Vec::with_capacity((img_w as usize * img_h as usize) / 6);
    JpegEncoder::new_with_quality(&mut jpeg, MCP_JPEG_QUALITY)
        .encode(rgb.as_raw(), img_w, img_h, ExtendedColorType::Rgb8)
        .context("Failed to encode MCP observe JPEG")?;
    let b64 = BASE64.encode(&jpeg);

    let mut text = format!(
        "Screen coordinate space: {}x{} (image: {}x{}, capture: {}x{} at origin ({}, {}))",
        screen.width, screen.height, img_w, img_h, capture_dims.0, capture_dims.1, origin.0, origin.1
    );
    if masked_count > 0 {
        text.push_str(&format!(
            "\nPrivacy mask applied to {masked_count} sensitive password/input region(s)."
        ));
    }
    if include_uia {
        text.push('\n');
        match snapshot {
            Some(snap) => text.push_str(&format_for_prompt(snap)),
            None => text.push_str("Foreground UIA: unavailable"),
        }
    }

    Ok(json!({
        "content": [
            {
                "type": "image",
                "data": b64,
                "mimeType": "image/jpeg",
            },
            {
                "type": "text",
                "text": text,
            }
        ],
        "isError": false,
    }))
}

fn video_frame_to_rgb(frame: VideoFrame) -> Result<RgbImage> {
    match frame {
        VideoFrame::Raw {
            format: RawPixelFormat::Rgb24,
            width,
            height,
            data,
        } => RgbImage::from_raw(width, height, data.to_vec())
            .context("Invalid RGB24 frame dimensions"),
        VideoFrame::Raw {
            format: RawPixelFormat::I420,
            width,
            height,
            data,
        } => i420_to_rgb(width, height, &data),
        VideoFrame::Jpeg(bytes) => {
            let img = image::load_from_memory(&bytes).context("Failed to decode captured JPEG")?;
            Ok(img.to_rgb8())
        }
    }
}

fn i420_to_rgb(width: u32, height: u32, data: &[u8]) -> Result<RgbImage> {
    let w = width as usize;
    let h = height as usize;
    let y_len = w * h;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let uv_len = uv_w * uv_h;
    if data.len() < y_len + 2 * uv_len {
        bail!("Truncated I420 frame");
    }
    let y_plane = &data[..y_len];
    let u_plane = &data[y_len..y_len + uv_len];
    let v_plane = &data[y_len + uv_len..y_len + 2 * uv_len];
    let mut rgb = vec![0u8; y_len * 3];
    for row in 0..h {
        let uv_row = (row / 2) * uv_w;
        for col in 0..w {
            let y = f32::from(y_plane[row * w + col]);
            let u = f32::from(u_plane[uv_row + col / 2]) - 128.0;
            let v = f32::from(v_plane[uv_row + col / 2]) - 128.0;
            let r = (y + 1.402 * v).round().clamp(0.0, 255.0) as u8;
            let g = (y - 0.344_136 * u - 0.714_136 * v)
                .round()
                .clamp(0.0, 255.0) as u8;
            let b = (y + 1.772 * u).round().clamp(0.0, 255.0) as u8;
            let idx = (row * w + col) * 3;
            rgb[idx] = r;
            rgb[idx + 1] = g;
            rgb[idx + 2] = b;
        }
    }
    RgbImage::from_raw(width, height, rgb).context("Invalid I420 output dimensions")
}

/// Complete JSON Schema definitions for all 13 Landdive MCP tools (8 desktop + 5 engineering crew).
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "desktop_observe",
            "description": "Capture the current desktop screen (JPEG image) and foreground Windows UI Automation (#N) control tree. Password fields are masked before encoding and sensitive password managers are blocked for privacy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_uia": {
                        "type": "boolean",
                        "description": "Include foreground Windows UI Automation (#N) control tree text (default: true)."
                    },
                    "max_elements": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "description": "Maximum number of UIA elements to include (default: 80)."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_click",
            "description": "Click on the desktop at screen coordinate (x, y) from desktop_observe. Enforces safety checks, self-window protection, and Windows UIPI checks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Horizontal coordinate in desktop_observe screen space."
                    },
                    "y": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Vertical coordinate in desktop_observe screen space."
                    },
                    "button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"],
                        "description": "Mouse button to click (default: \"left\")."
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 3,
                        "description": "Number of clicks: 1 for single, 2 for double, 3 for triple (default: 1)."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional brief description of the click target for safety auditing."
                    }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_type",
            "description": "Type Unicode or ASCII text into the focused window. Destructive shell commands and LOLBins are blocked by the safety gate.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Text to type into the active window."
                    }
                },
                "required": ["text"],
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_hotkey",
            "description": "Press a keyboard shortcut such as [\"ctrl\", \"c\"]. High-risk system hotkeys (Alt+F4, Win+R, Shift+Delete, Ctrl+Alt+Del, Win+X, Win+L) are blocked by the safety gate.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "minLength": 1
                        },
                        "minItems": 1,
                        "description": "Key names to press together, e.g. [\"ctrl\", \"s\"]."
                    }
                },
                "required": ["keys"],
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_open",
            "description": "Safely open an application, folder, or allowlisted URL (http/https/ms-settings). Enforces dangerous-tool blocking and Windows open allowlist policy.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Application name/alias, folder path, or allowlisted URL."
                    }
                },
                "required": ["target"],
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_ink_annotate",
            "description": "Render a visual guidance annotation (box, circle, arrow, or text) on Landdive's click-through transparent desktop overlay.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["box", "circle", "arrow", "text"],
                        "description": "Annotation primitive to draw."
                    },
                    "x": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Primary X coordinate (left for box, center for circle, start for arrow, anchor for text)."
                    },
                    "y": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Primary Y coordinate (top for box, center for circle, start for arrow, anchor for text)."
                    },
                    "x2": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Secondary X coordinate (right edge for box, end point for arrow)."
                    },
                    "y2": {
                        "type": "number",
                        "minimum": 0,
                        "description": "Secondary Y coordinate (bottom edge for box, end point for arrow)."
                    },
                    "radius": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Circle radius in screen pixels (default: 36)."
                    },
                    "text": {
                        "type": "string",
                        "description": "Label text (required when kind=\"text\", optional callout label for shapes)."
                    },
                    "color": {
                        "type": "string",
                        "description": "Named color (cyan, yellow, green, red, orange, blue, white, etc.) or #RRGGBB hex."
                    }
                },
                "required": ["kind", "x", "y"],
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_ink_clear",
            "description": "Clear all annotations from Landdive's click-through transparent desktop overlay.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "desktop_list_skills",
            "description": "List built-in and custom Visual Skills (reusable desktop SOP templates with id, name, mode, description, prompt, and signature verification status). Supports optional tag or keyword query filtering.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tag": {
                        "type": "string",
                        "description": "Optional case-insensitive tag or mode filter (e.g. \"guide\", \"drive\", \"系统设置\")."
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive keyword filter matching id, name, description, prompt, or tags."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "crew_start",
            "description": "启动工程多机器人 Crew（非阻塞立即返回）。支持自然语言 goal（由 planner 拆解 DAG）或显式 tasks 任务卡数组（至少给其一）。运行期间用 crew_status 轮询进度、crew_steer 实时插话纠偏。绝不返回或记录 api_key。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": {
                        "type": "string",
                        "description": "自然语言工程目标（与 tasks 二选一或同时提供）。"
                    },
                    "tasks": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "可选显式任务卡 JSON 数组（字段：id, title, goal, write_scope, requirements, acceptance, boundaries, depends_on, owner）。"
                    },
                    "workspace": {
                        "type": "string",
                        "description": "工程工作区目录（默认当前目录）。"
                    },
                    "extra_skill_dirs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "额外工程技能扫描目录列表（自动包含本地 mstack/pstack 预置包）。"
                    },
                    "model": {
                        "type": "string",
                        "description": "可选模型名覆盖默认 LlmConfig.model。"
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["drive", "guide", "dry-run"],
                        "description": "运行模式（默认取当前 agent_mode，企业策略 force_agent_mode 优先）。"
                    },
                    "base_url": {
                        "type": "string",
                        "description": "可选 OpenAI 兼容接口 base_url 覆盖。"
                    },
                    "provider": {
                        "type": "string",
                        "description": "可选 provider 覆盖（openai-compatible / anthropic / gemini / skydive 或 deepseek、qwen、kimi 等别名）。"
                    },
                    "replace": {
                        "type": "boolean",
                        "description": "若已有运行中的 Crew，为 true 时先 stop 旧实例再启动（默认 false 报错提示）。"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "crew_status",
            "description": "查询工程 Crew 当前状态与各任务验收裁决（只读，立即返回快照；可选 wait_secs 在有状态/进度变化或超时前短暂等待，上限 5 秒）。未启动过时返回 state=Idle。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "wait_secs": {
                        "type": "number",
                        "minimum": 0,
                        "maximum": 5,
                        "description": "最长等待秒数（0..=5，默认 0 立即返回快照）。"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "crew_steer",
            "description": "实时对话插话/转向纠偏主入口。支持自由转向文本、@开发/@审查/@验收/@治理/@规划 或 @bot_id 定向消息，以及 暂停/继续/停止/进度 或 /pause /resume /stop /status 中文与斜杠命令。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "minLength": 1,
                        "description": "非空插话或控制指令文本。"
                    }
                },
                "required": ["text"],
                "additionalProperties": false
            }
        },
        {
            "name": "crew_control",
            "description": "程序化直接控制工程 Crew（pause / resume / stop），不经自然语言解析。未启动 Crew 时返回 ok=false 的正常 JSON 结果。暂停/停止在企业只读策略下同样可用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["pause", "resume", "stop"],
                        "description": "控制动作：pause 暂停、resume 恢复、stop 急停并取消子进程树。"
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        },
        {
            "name": "crew_skills",
            "description": "离线列出已加载的工程技能（内置治理技能 + ~/.config/alma/skills + mstack/pstack 预置包 + extra_dirs），无需 LLM API Key 或启动 Crew。description 截断至 200 字。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "可选关键词过滤（匹配 id / name / description / tags）。"
                    },
                    "extra_dirs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "额外扫描的技能父目录列表。"
                    },
                    "workspace": {
                        "type": "string",
                        "description": "可选工作区目录（用于发现 .claude/.agents/.cursor/skills）。"
                    }
                },
                "additionalProperties": false
            }
        }
    ])
}

/// Serve JSON-RPC 2.0 lines from `reader` and write compact newline-delimited JSON responses to `writer`.
pub async fn serve_streams<R, W>(
    mut reader: R,
    mut writer: W,
    server: &mut McpServer,
) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: Write,
{
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = reader
            .read_line(&mut line)
            .await
            .context("Failed reading MCP request from stdin")?;
        if bytes_read == 0 {
            break;
        }
        if let Some(resp) = server.handle_line(&line).await {
            let encoded =
                serde_json::to_string(&resp).context("Failed serializing MCP JSON-RPC response")?;
            writeln!(writer, "{encoded}").context("Failed writing MCP response to stdout")?;
            writer.flush().context("Failed flushing MCP stdout")?;
        }
    }
    server.shutdown().await;
    Ok(())
}

/// Duplicate the process stdout handle for exclusive MCP JSON-RPC output and redirect the
/// process-wide `STD_OUTPUT_HANDLE` / fd 1 to stderr so incidental `println!` calls from
/// desktop backends or overlays can never corrupt the JSON-RPC stream.
#[cfg(windows)]
fn acquire_protocol_stdout() -> Box<dyn Write + Send> {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle};
    use windows_sys::Win32::{
        Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE},
        System::{
            Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
            Threading::GetCurrentProcess,
        },
    };

    // SAFETY: Win32 handle duplication and standard-handle redirection follow Windows handle
    // ownership rules; the duplicated handle is owned by the returned `File`, and any failed
    // `SetStdHandle` for NUL closes the temporary handle immediately.
    unsafe {
        let stdout_handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if stdout_handle.is_null() || stdout_handle == INVALID_HANDLE_VALUE {
            return Box::new(io::stdout());
        }
        let proc = GetCurrentProcess();
        let mut dup_handle: HANDLE = std::ptr::null_mut();
        let ok = DuplicateHandle(
            proc,
            stdout_handle,
            proc,
            &mut dup_handle,
            0,
            0, // Non-inheritable so child processes spawned by desktop_open cannot hold stdout open.
            DUPLICATE_SAME_ACCESS,
        );
        if ok == 0 || dup_handle.is_null() || dup_handle == INVALID_HANDLE_VALUE {
            return Box::new(io::stdout());
        }

        let stderr_handle = GetStdHandle(STD_ERROR_HANDLE);
        if !stderr_handle.is_null() && stderr_handle != INVALID_HANDLE_VALUE {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, stderr_handle);
        } else if let Ok(null_file) = std::fs::OpenOptions::new().write(true).open(r"\\.\NUL") {
            let null_handle = null_file.into_raw_handle();
            if SetStdHandle(STD_OUTPUT_HANDLE, null_handle) == 0 {
                drop(std::fs::File::from_raw_handle(null_handle));
            }
        }

        Box::new(std::fs::File::from_raw_handle(dup_handle))
    }
}

#[cfg(unix)]
fn acquire_protocol_stdout() -> Box<dyn Write + Send> {
    match rustix::io::dup(rustix::stdio::stdout()) {
        Ok(dup_fd) => {
            let _ = rustix::stdio::dup2_stdout(rustix::stdio::stderr());
            Box::new(std::fs::File::from(dup_fd))
        }
        Err(_) => Box::new(io::stdout()),
    }
}

#[cfg(not(any(windows, unix)))]
fn acquire_protocol_stdout() -> Box<dyn Write + Send> {
    Box::new(io::stdout())
}

/// Entrypoint for `landdive --mcp` / `landdive mcp`.
pub async fn run(opts: Options) -> Result<()> {
    let protocol_out = acquire_protocol_stdout();
    eprintln!(
        "[MCP] Landdive v{} MCP stdio server ready (protocol {}, mode={:?})",
        env!("CARGO_PKG_VERSION"),
        MCP_PROTOCOL_VERSION,
        opts.mode
    );
    let stdin = BufReader::new(tokio::io::stdin());
    let mut server = McpServer::new(opts);
    serve_streams(stdin, protocol_out, &mut server).await
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn untasked_pixel_click_needs_confirm_while_reasoned_click_runs() {
        let mut server = sandbox_server();
        let blocked = server.tool_desktop_click(&json!({"x": 40, "y": 40})).await;
        assert_eq!(blocked["isError"], true);
        let msg = blocked["content"][0]["text"].as_str().unwrap_or("");
        assert!(msg.contains("Confirmation required") && msg.contains("reason"), "msg: {msg}");
        assert!(server.backend.is_none(), "blocked click must not open backend");

        // UIA element target or explicit reason bypasses the untasked gate.
        assert!(mcp_untasked_pixel_needs_confirm("desktop_click", &json!({"x":1,"y":2,"element_index":3})).is_none());
        let allowed = server.tool_desktop_click(&json!({"x": 40, "y": 40, "reason": "点击用户确认的确定按钮"})).await;
        assert_eq!(allowed["isError"], false, "reasoned click in sandbox should succeed: {allowed}");
    }

    #[tokio::test(start_paused = true)]
    async fn mcp_tool_timeout_returns_tool_error_shape() {
        let timeout_res = tokio::time::timeout(
            mcp_tool_timeout("desktop_observe"),
            tokio::time::sleep(std::time::Duration::from_secs(60)),
        ).await;
        assert!(timeout_res.is_err(), "hung capture must hit timeout");
        let err = tool_error("MCP 工具 desktop_observe 执行超时");
        assert_eq!(err["isError"], true);
        assert!(err["content"][0]["text"].as_str().unwrap().contains("超时"));
        assert_eq!(mcp_tool_timeout("desktop_observe"), std::time::Duration::from_secs(10));
        assert_eq!(mcp_tool_timeout("desktop_click"), std::time::Duration::from_secs(15));
    }

    use super::*;
    use clap::Parser;

    fn sandbox_server() -> McpServer {
        let opts = Options::parse_from(["landdive", "--mcp", "--mode", "sandbox"]);
        McpServer::with_policy(opts, EnterprisePolicy::default())
    }

    fn sandbox_server_with_policy(policy: EnterprisePolicy) -> McpServer {
        let opts = Options::parse_from(["landdive", "--mcp", "--mode", "sandbox"]);
        McpServer::with_policy(opts, policy)
    }

    #[tokio::test]
    async fn initialize_ping_and_notification_follow_mcp_jsonrpc_contract() {
        let mut server = sandbox_server();

        let init = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "1.0" }
                }
            }))
            .await
            .expect("initialize must return a response");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert_eq!(init["result"]["serverInfo"]["name"], "landdive");
        assert_eq!(
            init["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );

        // `notifications/initialized` without `id` must NOT produce any response.
        let notif = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .await;
        assert!(notif.is_none());

        let ping = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": "ping-1",
                "method": "ping"
            }))
            .await
            .expect("ping must return a response");
        assert_eq!(ping["id"], "ping-1");
        assert_eq!(ping["result"], json!({}));

        // Pure protocol handshakes must not eagerly initialize the desktop backend.
        assert!(server.backend.is_none());
    }

    #[tokio::test]
    async fn tools_list_exposes_all_thirteen_tools_with_valid_schemas() {
        let mut server = sandbox_server();
        let resp = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .await
            .expect("tools/list must respond");
        let tools = resp["result"]["tools"]
            .as_array()
            .expect("tools must be an array");
        assert_eq!(tools.len(), 13);

        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(
            names,
            vec![
                "desktop_observe",
                "desktop_click",
                "desktop_type",
                "desktop_hotkey",
                "desktop_open",
                "desktop_ink_annotate",
                "desktop_ink_clear",
                "desktop_list_skills",
                "crew_start",
                "crew_status",
                "crew_steer",
                "crew_control",
                "crew_skills",
            ]
        );

        for tool in tools {
            assert!(
                tool["name"].as_str().is_some_and(|n| !n.is_empty()),
                "tool entry missing name"
            );
            assert!(
                tool["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "tool {} missing description",
                tool["name"]
            );
            assert_eq!(
                tool["inputSchema"]["type"], "object",
                "tool {} inputSchema must be object",
                tool["name"]
            );
            assert!(
                tool["inputSchema"]["properties"].is_object(),
                "tool {} missing properties",
                tool["name"]
            );
        }
        assert!(server.backend.is_none());
    }

    #[tokio::test]
    async fn crew_tools_offline_status_control_steer_and_skills() -> Result<()> {
        let mut server = sandbox_server();

        let status = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 501,
                "method": "tools/call",
                "params": { "name": "crew_status", "arguments": {} }
            }))
            .await
            .expect("crew_status response");
        assert_eq!(status["result"]["isError"], false);
        let body: Value =
            serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap())?;
        assert_eq!(body["state"], "Idle");
        assert_eq!(body["tasks"], json!([]));

        for (idx, action) in ["pause", "resume", "stop"].into_iter().enumerate() {
            let resp = server
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 510 + idx,
                    "method": "tools/call",
                    "params": { "name": "crew_control", "arguments": { "action": action } }
                }))
                .await
                .expect("crew_control response");
            assert_eq!(resp["result"]["isError"], false);
            let b: Value =
                serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())?;
            assert_eq!(b["ok"], false);
        }

        let empty_steer = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 520,
                "method": "tools/call",
                "params": { "name": "crew_steer", "arguments": { "text": "   " } }
            }))
            .await
            .expect("crew_steer response");
        assert_eq!(empty_steer["result"]["isError"], true);
        assert!(
            empty_steer["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("参数错误")
        );

        let empty_start = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 521,
                "method": "tools/call",
                "params": { "name": "crew_start", "arguments": {} }
            }))
            .await
            .expect("crew_start response");
        assert_eq!(empty_start["result"]["isError"], true);

        let tmp = tempfile::tempdir()?;
        let skill_dir = tmp.path().join("test-crew-custom-skill");
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: test-crew-custom-skill\ndescription: 专门用于 S3 MCP 离线测试的自定义工程技能\n---\n\n# Test Skill\n",
        )?;

        let skills_resp = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 530,
                "method": "tools/call",
                "params": {
                    "name": "crew_skills",
                    "arguments": { "extra_dirs": [tmp.path().to_string_lossy()], "query": "test-crew-custom-skill" }
                }
            }))
            .await
            .expect("crew_skills response");
        assert_eq!(skills_resp["result"]["isError"], false);
        let skills_body: Value = serde_json::from_str(
            skills_resp["result"]["content"][0]["text"].as_str().unwrap(),
        )?;
        assert!(skills_body["count"].as_u64().unwrap_or(0) >= 1);
        let found = skills_body["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "test-crew-custom-skill")
            .expect("custom test skill should be discovered");
        assert_eq!(found["name"], "test-crew-custom-skill");
        assert_eq!(found["builtin"], false);
        assert!(
            found["description"]
                .as_str()
                .unwrap_or("")
                .contains("S3 MCP")
        );
        assert!(found["source"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(server.backend.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn crew_start_blocked_by_guide_policy_and_control_allowed() {
        let mut server = sandbox_server_with_policy(EnterprisePolicy {
            force_agent_mode: Some(AgentMode::Guide),
            ..Default::default()
        });
        let start = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 540,
                "method": "tools/call",
                "params": { "name": "crew_start", "arguments": { "goal": "test" } }
            }))
            .await
            .expect("crew_start policy response");
        assert_eq!(start["result"]["isError"], true);

        let control = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 541,
                "method": "tools/call",
                "params": { "name": "crew_control", "arguments": { "action": "stop" } }
            }))
            .await
            .expect("crew_control policy response");
        assert_eq!(control["result"]["isError"], false);
        assert!(server.backend.is_none());
    }

    #[tokio::test]
    async fn unknown_method_and_malformed_json_return_standard_jsonrpc_errors() {
        let mut server = sandbox_server();

        let unknown = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "resources/nonexistent"
            }))
            .await
            .expect("unknown method must return JSON-RPC error");
        assert_eq!(unknown["id"], 99);
        assert_eq!(unknown["error"]["code"], ERR_METHOD_NOT_FOUND);

        let parse_err = server
            .handle_line("{not valid json")
            .await
            .expect("parse error must return JSON-RPC error");
        assert_eq!(parse_err["id"], Value::Null);
        assert_eq!(parse_err["error"]["code"], ERR_PARSE);

        let unknown_tool = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 100,
                "method": "tools/call",
                "params": { "name": "desktop_nuke", "arguments": {} }
            }))
            .await
            .expect("unknown tool must return JSON-RPC error");
        assert_eq!(unknown_tool["error"]["code"], ERR_INVALID_PARAMS);
    }

    #[tokio::test]
    async fn dangerous_actions_are_hard_blocked_before_opening_backend() {
        let mut server = sandbox_server();

        let blocked_cases = [
            (
                "desktop_hotkey",
                json!({ "keys": ["alt", "f4"] }),
                "Alt+F4",
            ),
            ("desktop_hotkey", json!({ "keys": ["win", "r"] }), "Win+R"),
            (
                "desktop_hotkey",
                json!({ "keys": ["shift", "delete"] }),
                "Shift+Delete",
            ),
            (
                "desktop_hotkey",
                json!({ "keys": ["ctrl", "alt", "del"] }),
                "Ctrl+Alt+Del",
            ),
            ("desktop_type", json!({ "text": "rm -rf /" }), "rm -rf"),
            (
                "desktop_type",
                json!({ "text": "powershell -enc SGVsbG8=" }),
                "powershell -enc",
            ),
            (
                "desktop_open",
                json!({ "target": "cmd.exe /c whoami" }),
                "cmd.exe",
            ),
            (
                "desktop_open",
                json!({ "target": r"C:\Temp\evil.bat" }),
                ".bat script",
            ),
            (
                "desktop_open",
                json!({ "target": "file:///C:/Windows/win.ini" }),
                "file URI",
            ),
            (
                "desktop_open",
                json!({ "target": r"\\evil-server\share\drop.exe" }),
                "UNC path",
            ),
            (
                "desktop_click",
                json!({ "x": 100, "y": 100, "reason": "点击确认付款按钮" }),
                "semantic payment click",
            ),
        ];

        for (idx, (tool, arguments, label)) in blocked_cases.into_iter().enumerate() {
            let resp = server
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": idx + 10,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments }
                }))
                .await
                .unwrap_or_else(|| panic!("expected response for {label}"));
            assert_eq!(
                resp["result"]["isError"], true,
                "expected safety gate to reject {label}: {resp}"
            );
            assert!(
                server.backend.is_none(),
                "blocked action `{label}` must never initialize or touch the backend"
            );
        }
    }

    #[test]
    fn observe_rendering_masks_sensitive_rects_and_blocks_sensitive_apps() -> Result<()> {
        let screen = Screen {
            width: 100,
            height: 100,
            ink: true,
        };

        // 1. Sensitive password manager app must not leak any image block.
        let sensitive_snap = ForegroundUiSnapshot {
            window_title: "1Password".to_owned(),
            process_name: "1password.exe".to_owned(),
            elements: Vec::new(),
            sensitive_rects: vec![(0, 0, 100, 100)],
            is_sensitive_app: true,
        };
        let blocked = render_observed_response(
            RgbImage::from_pixel(100, 100, image::Rgb([250, 250, 250])),
            screen,
            (0, 0),
            (100, 100),
            Some(&sensitive_snap),
            true,
        )?;
        let content = blocked["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["type"], "text");
        assert!(content[0]["text"].as_str().unwrap().contains("1password.exe"));

        // 2. Password rectangle on normal app must be masked dark before JPEG encoding.
        let password_snap = ForegroundUiSnapshot {
            window_title: "Login".to_owned(),
            process_name: "browser.exe".to_owned(),
            elements: Vec::new(),
            sensitive_rects: vec![(20, 20, 80, 80)],
            is_sensitive_app: false,
        };
        let white_img = RgbImage::from_pixel(100, 100, image::Rgb([245, 245, 245]));
        let masked = render_observed_response(
            white_img,
            screen,
            (0, 0),
            (100, 100),
            Some(&password_snap),
            true,
        )?;
        let items = masked["content"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "image");
        assert_eq!(items[0]["mimeType"], "image/jpeg");
        let jpeg_bytes = BASE64.decode(items[0]["data"].as_str().unwrap())?;
        let decoded = image::load_from_memory(&jpeg_bytes)?.to_rgb8();
        let center_px = decoded.get_pixel(50, 50);
        assert!(
            center_px[0] < 45 && center_px[1] < 45 && center_px[2] < 55,
            "expected masked center pixel to be dark, got {center_px:?}"
        );
        let outside_px = decoded.get_pixel(5, 5);
        assert!(
            outside_px[0] > 220 && outside_px[1] > 220 && outside_px[2] > 220,
            "expected unmasked corner pixel to remain white, got {outside_px:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn serve_streams_roundtrips_pipeline_and_sandbox_observe_ink_tools() -> Result<()> {
        let mut server = sandbox_server();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"desktop_observe\",\"arguments\":{}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"desktop_ink_annotate\",\"arguments\":{\"kind\":\"box\",\"x\":20,\"y\":20,\"x2\":120,\"y2\":80,\"text\":\"Check\",\"color\":\"cyan\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"desktop_ink_clear\",\"arguments\":{}}}\n",
        );
        let mut output = Vec::new();
        serve_streams(io::Cursor::new(input.as_bytes()), &mut output, &mut server).await?;

        let text = String::from_utf8(output)?;
        let lines: Vec<&str> = text.lines().collect();
        // 5 requests produce 5 responses; `notifications/initialized` produces 0 lines.
        assert_eq!(lines.len(), 5, "unexpected stdout lines: {text}");

        let r1: Value = serde_json::from_str(lines[0])?;
        assert_eq!(r1["id"], 1);
        assert_eq!(r1["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        let r2: Value = serde_json::from_str(lines[1])?;
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["tools"].as_array().unwrap().len(), 13);

        let r3: Value = serde_json::from_str(lines[2])?;
        assert_eq!(r3["id"], 3);
        assert_eq!(r3["result"]["isError"], false);
        assert_eq!(r3["result"]["content"][0]["type"], "image");
        let jpeg = BASE64.decode(r3["result"]["content"][0]["data"].as_str().unwrap())?;
        assert!(jpeg.starts_with(&[0xff, 0xd8]));

        let r4: Value = serde_json::from_str(lines[3])?;
        assert_eq!(r4["id"], 4);
        assert_eq!(r4["result"]["isError"], false);

        let r5: Value = serde_json::from_str(lines[4])?;
        assert_eq!(r5["id"], 5);
        assert_eq!(r5["result"]["isError"], false);

        Ok(())
    }

    #[tokio::test]
    async fn desktop_list_skills_returns_builtin_sops_and_supports_filters() -> Result<()> {
        let mut server = sandbox_server();
        let resp = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 201,
                "method": "tools/call",
                "params": { "name": "desktop_list_skills", "arguments": {} }
            }))
            .await
            .expect("desktop_list_skills must respond");
        assert_eq!(resp["result"]["isError"], false);
        assert!(
            server.backend.is_none(),
            "desktop_list_skills must not open desktop backend"
        );

        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        let body: Value = serde_json::from_str(text)?;
        let skills = body["skills"].as_array().expect("skills array");
        assert!(
            skills.len() >= 6,
            "expected at least 6 built-in skills, got {}",
            skills.len()
        );
        assert!(skills.iter().any(|s| {
            s["id"] == "builtin-find-settings"
                && s["mode"] == "guide"
                && s["verified"] == true
                && s["prompt"].as_str().is_some_and(|p| !p.is_empty())
        }));

        // 按 tag 与 query 过滤
        let filtered = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 202,
                "method": "tools/call",
                "params": {
                    "name": "desktop_list_skills",
                    "arguments": { "tag": "dry-run", "query": "下载" }
                }
            }))
            .await
            .expect("filtered response");
        assert_eq!(filtered["result"]["isError"], false);
        let filtered_body: Value =
            serde_json::from_str(filtered["result"]["content"][0]["text"].as_str().unwrap())?;
        let filtered_skills = filtered_body["skills"].as_array().unwrap();
        assert!(!filtered_skills.is_empty());
        assert!(
            filtered_skills
                .iter()
                .all(|s| s["id"] == "builtin-organize-downloads" || s["mode"] == "dry-run")
        );
        Ok(())
    }

    #[tokio::test]
    async fn enterprise_policy_disable_mcp_blocks_every_tool_call() {
        let mut server = sandbox_server_with_policy(EnterprisePolicy {
            disable_mcp: true,
            ..Default::default()
        });

        for (idx, tool) in ["desktop_list_skills", "desktop_observe", "desktop_click"]
            .into_iter()
            .enumerate()
        {
            let resp = server
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 300 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": {} }
                }))
                .await
                .expect("policy error response");
            assert_eq!(resp["result"]["isError"], true);
            let msg = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                msg.contains("组织安全策略已禁用 MCP 桌面控制通道"),
                "unexpected disable_mcp error for {tool}: {msg}"
            );
            assert!(server.backend.is_none());
        }
    }

    #[tokio::test]
    async fn enterprise_policy_guide_mode_blocks_write_tools_and_allows_readonly_tools() {
        let mut server = sandbox_server_with_policy(EnterprisePolicy {
            force_agent_mode: Some(AgentMode::Guide),
            ..Default::default()
        });

        // 写操作工具全部被策略硬拦截且不初始化后端
        for (idx, (tool, args)) in [
            ("desktop_click", json!({ "x": 50, "y": 50 })),
            ("desktop_type", json!({ "text": "hello" })),
            ("desktop_hotkey", json!({ "keys": ["ctrl", "c"] })),
            ("desktop_open", json!({ "target": "notepad" })),
        ]
        .into_iter()
        .enumerate()
        {
            let resp = server
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 400 + idx,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                }))
                .await
                .expect("write tool blocked response");
            assert_eq!(
                resp["result"]["isError"], true,
                "expected Guide policy to block {tool}: {resp}"
            );
            assert!(server.backend.is_none());
        }

        // 只读工具（desktop_list_skills / desktop_observe / desktop_ink_clear）正常放行
        let list_resp = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 410,
                "method": "tools/call",
                "params": { "name": "desktop_list_skills", "arguments": {} }
            }))
            .await
            .expect("list skills response");
        assert_eq!(list_resp["result"]["isError"], false);

        let observe_resp = server
            .handle_message(json!({
                "jsonrpc": "2.0",
                "id": 411,
                "method": "tools/call",
                "params": { "name": "desktop_observe", "arguments": {} }
            }))
            .await
            .expect("observe response");
        assert_eq!(observe_resp["result"]["isError"], false);
    }
}
