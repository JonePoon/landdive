//! Native LLM bot execution loop (`NativeBotRunner`), balanced JSON action extractor,
//! workspace-jailed tools (`list_files`, `read_file`, `grep_files`, `write_file`, `run_command`,
//! `read_skill`, `finish`), and `MockBotRunner` for offline end-to-end testing.

use std::{
    collections::VecDeque,
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::{
    crew::{
        bot::{BotExecutorKind, BotRunContext, BotRunReport, BotRunner, CrewRuntimeHandle},
        cli_worker::run_cli_worker,
        exec::{is_mutating_shell_command, run_shell_command},
        locks::{normalize_rel_path, path_in_scope},
        types::CrewEvent,
    },
    llm::{
        AgentMode, LlmConfig, LlmProviderKind,
        client::{LlmClient, LlmMessage},
        config::redact_secret,
    },
    policy::{apply_policy_to_llm_config, check_endpoint_allowed},
};

const MAX_READ_BYTES: usize = 32 * 1024;
const MAX_LIST_ENTRIES: usize = 200;
const MAX_GREP_MATCHES: usize = 50;
const MAX_ACTIONS_PER_TURN: usize = 6;
const SKIP_WALK_DIRS: &[&str] = &[".git", "target", "node_modules", ".worktrees"];

/// Extract the first balanced JSON object `{...}` or array `[...]` from model output,
/// tolerating markdown code fences and surrounding prose while respecting string escapes.
pub fn extract_first_balanced_json(text: &str) -> Result<Value, String> {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut open_ch = b'{';
    let mut close_ch = b'}';

    for (i, &b) in bytes.iter().enumerate() {
        if b == b'{' || b == b'[' {
            start = Some(i);
            open_ch = b;
            close_ch = if b == b'{' { b'}' } else { b']' };
            break;
        }
    }
    let Some(s) = start else {
        return Err("回复中未找到 JSON 对象或数组".to_owned());
    };

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (i, &b) in bytes.iter().enumerate().skip(s) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            ch if ch == open_ch => depth += 1,
            ch if ch == close_ch => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let slice = &text[s..=i];
                    return serde_json::from_str::<Value>(slice)
                        .map_err(|e| format!("JSON 语法解析失败：{e}"));
                }
            }
            _ => {}
        }
    }

    Err("JSON 括号未配平".to_owned())
}

/// Parsed single tool call from a model turn.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedToolAction {
    pub tool: String,
    pub args: Value,
}

/// Parsed model turn output (`thought` + 1..N `actions`).
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedModelTurn {
    pub thought: String,
    pub actions: Vec<ParsedToolAction>,
}

/// Parse a model reply into structured tool actions.
///
/// Accepts either:
/// - `{"thought": "...", "actions": [{"tool": "...", "args": {...}}]}`
/// - `{"tool": "...", "args": {...}}`
pub fn parse_model_turn(text: &str) -> Result<ParsedModelTurn, String> {
    let val = extract_first_balanced_json(text)?;
    let Some(obj) = val.as_object() else {
        return Err("顶层 JSON 必须是对象".to_owned());
    };
    let thought = obj
        .get("thought")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let mut actions = Vec::new();
    if let Some(arr) = obj.get("actions").and_then(Value::as_array) {
        for item in arr {
            let Some(tool) = item.get("tool").and_then(Value::as_str) else {
                return Err("actions 元素缺少字符串字段 `tool`".to_owned());
            };
            let args = item.get("args").cloned().unwrap_or_else(|| json!({}));
            actions.push(ParsedToolAction {
                tool: tool.trim().to_owned(),
                args,
            });
        }
    } else if let Some(tool) = obj.get("tool").and_then(Value::as_str) {
        let args = obj.get("args").cloned().unwrap_or_else(|| json!({}));
        actions.push(ParsedToolAction {
            tool: tool.trim().to_owned(),
            args,
        });
    } else {
        return Err("JSON 缺少 `actions` 数组或 `tool` 字段".to_owned());
    }

    if actions.is_empty() {
        return Err("actions 数组不能为空".to_owned());
    }
    Ok(ParsedModelTurn { thought, actions })
}

/// Check whether a workspace-relative path looks like a sensitive secret file that must never be
/// read and leaked to an LLM.
pub fn is_sensitive_file_path(rel_norm: &str) -> bool {
    let lower = rel_norm.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if file_name == ".env" || file_name.starts_with(".env.") {
        return true;
    }
    if file_name.ends_with(".pem")
        || file_name.ends_with(".key")
        || file_name.ends_with(".p12")
        || file_name.ends_with(".pfx")
    {
        return true;
    }
    if file_name.contains("secret") || file_name.contains("credential") {
        return true;
    }
    false
}

/// Build a bot-specific [`LlmConfig`] applying overrides, enterprise policy, and provider checks.
pub fn build_bot_llm_config(ctx: &BotRunContext) -> Result<LlmConfig> {
    let mut cfg = ctx.base_llm.clone();
    if let Some(m) = ctx.bot.model_override.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.model = m.to_owned();
    }
    if let Some(u) = ctx.bot.base_url_override.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.base_url = u.to_owned();
    }
    if let Some(env_name) = ctx.bot.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && let Ok(val) = std::env::var(env_name)
        && !val.trim().is_empty()
    {
        cfg.api_key = val;
    }
    apply_policy_to_llm_config(&mut cfg);
    // Engineering bots write full source files and structured verdicts, not real-time game moves;
    // game mode caps max_tokens at 1024 and truncates write_file payloads and JSON verdicts.
    cfg.realtime_game_mode = false;
    check_endpoint_allowed(&cfg.base_url)?;

    if matches!(
        cfg.provider,
        LlmProviderKind::GeminiLive | LlmProviderKind::Skydive
    ) {
        bail!(
            "当前模型提供方 `{}` 为实时屏幕流专用，不支持工程 Crew 文本编排；请为 Crew 选择聊天型模型（如 deepseek/qwen/claude/gpt/ollama）",
            cfg.provider.label()
        );
    }
    Ok(cfg)
}

/// Default production [`BotRunner`] supporting Native LLM JSON tool loop and external CLI adapters.
#[derive(Clone, Debug, Default)]
pub struct NativeBotRunner;

impl BotRunner for NativeBotRunner {
    fn run_turn<'a>(
        &'a self,
        ctx: BotRunContext,
        handle: Arc<dyn CrewRuntimeHandle>,
    ) -> Pin<Box<dyn Future<Output = Result<BotRunReport>> + Send + 'a>> {
        Box::pin(async move {
            if ctx.bot.executor != BotExecutorKind::Native {
                if !handle.wait_if_paused().await {
                    return Ok(BotRunReport {
                        summary: "任务已停止".to_owned(),
                        stopped: true,
                        ..Default::default()
                    });
                }
                let cancel = handle.cancel_token();
                return run_cli_worker(&ctx, &cancel).await;
            }

            let llm_cfg = build_bot_llm_config(&ctx)?;
            let api_key = llm_cfg.api_key.clone();
            let client = LlmClient::new(llm_cfg)
                .map_err(|e| anyhow!("初始化模型客户端失败：{}", redact_secret(&e.to_string(), Some(&api_key))))?;

            let system_prompt = build_native_system_prompt(&ctx);
            let mut messages = vec![LlmMessage {
                role: "user".to_owned(),
                text: ctx.initial_prompt.clone(),
                image_jpeg_b64: None,
            }];

            let mut llm_calls = 0u64;
            let mut consecutive_parse_errors = 0u32;
            let mut restatement: Option<String> = None;
            let max_turns = ctx.max_turns.max(1);

            for _turn in 0..max_turns {
                if handle.is_stopped() {
                    return Ok(BotRunReport {
                        summary: "任务已被用户停止".to_owned(),
                        restatement,
                        llm_calls,
                        stopped: true,
                        ..Default::default()
                    });
                }
                if !handle.wait_if_paused().await {
                    return Ok(BotRunReport {
                        summary: "任务在暂停期间被停止".to_owned(),
                        restatement,
                        llm_calls,
                        stopped: true,
                        ..Default::default()
                    });
                }

                let steer_msgs = handle.drain_steering(&ctx.bot.id);
                if !steer_msgs.is_empty() {
                    let combined = steer_msgs.join("\n");
                    messages.push(LlmMessage {
                        role: "user".to_owned(),
                        text: format!("[实时用户插话/纠偏]\n{combined}\n请据此调整后续方向。"),
                        image_jpeg_b64: None,
                    });
                }

                if let Err(budget_msg) = handle.record_llm_call(1) {
                    return Ok(BotRunReport {
                        summary: budget_msg,
                        restatement,
                        llm_calls,
                        budget_exhausted: true,
                        ..Default::default()
                    });
                }
                llm_calls += 1;

                let cancel = handle.cancel_token();
                let reply = tokio::select! {
                    res = client.chat_vision_with_usage(&system_prompt, &messages) => {
                        res.map_err(|e| anyhow!("模型调用失败：{}", redact_secret(&e.to_string(), Some(&api_key))))?
                    }
                    _ = cancel.cancelled() => {
                        return Ok(BotRunReport {
                            summary: "模型请求已被用户急停中止".to_owned(),
                            restatement,
                            llm_calls,
                            stopped: true,
                            ..Default::default()
                        });
                    }
                };

                messages.push(LlmMessage {
                    role: "assistant".to_owned(),
                    text: reply.text.clone(),
                    image_jpeg_b64: None,
                });

                let parsed = match parse_model_turn(&reply.text) {
                    Ok(p) => {
                        consecutive_parse_errors = 0;
                        p
                    }
                    Err(err) => {
                        consecutive_parse_errors += 1;
                        if consecutive_parse_errors > 2 {
                            bail!("模型连续 {} 次输出非法 JSON：{err}", consecutive_parse_errors);
                        }
                        messages.push(LlmMessage {
                            role: "user".to_owned(),
                            text: format!(
                                "你的上一条回复不是合法的工具 JSON（{err}）。请仅输出一个 JSON 对象：{{\"thought\":\"...\",\"actions\":[{{\"tool\":\"...\",\"args\":{{...}}}}]}}。"
                            ),
                            image_jpeg_b64: None,
                        });
                        continue;
                    }
                };

                if restatement.is_none() && !parsed.thought.trim().is_empty() {
                    restatement = Some(parsed.thought.trim().chars().take(300).collect());
                }

                let mut tool_results = Vec::new();
                let mut extra_steers = Vec::new();
                for action in parsed.actions.into_iter().take(MAX_ACTIONS_PER_TURN) {
                    if handle.is_stopped() {
                        return Ok(BotRunReport {
                            summary: "任务已被用户停止".to_owned(),
                            restatement,
                            llm_calls,
                            stopped: true,
                            ..Default::default()
                        });
                    }
                    if !handle.wait_if_paused().await {
                        return Ok(BotRunReport {
                            summary: "任务在暂停期间被停止".to_owned(),
                            restatement,
                            llm_calls,
                            stopped: true,
                            ..Default::default()
                        });
                    }
                    extra_steers.extend(handle.drain_steering(&ctx.bot.id));
                    if action.tool == "finish" {
                        let raw_summary = action
                            .args
                            .get("summary")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let files_changed = action
                            .args
                            .get("files_changed")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToOwned::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let open_issues: Vec<String> = action
                            .args
                            .get("open_issues")
                            .or_else(|| action.args.get("issues"))
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToOwned::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let summary = if let Some(approve) =
                            action.args.get("approve").and_then(Value::as_bool)
                        {
                            let has_nested_approve = extract_first_balanced_json(&raw_summary)
                                .ok()
                                .and_then(|v| v.get("approve").and_then(Value::as_bool))
                                .is_some();
                            if has_nested_approve {
                                raw_summary
                            } else {
                                json!({
                                    "approve": approve,
                                    "issues": open_issues,
                                    "summary": raw_summary,
                                })
                                .to_string()
                            }
                        } else {
                            raw_summary
                        };
                        return Ok(BotRunReport {
                            summary,
                            restatement,
                            files_changed,
                            open_issues,
                            llm_calls,
                            stopped: false,
                            budget_exhausted: false,
                        });
                    }

                    let out = execute_tool_action(&ctx, &handle, &action).await;
                    tool_results.push(format!("[工具 {} 结果]\n{}", action.tool, out));
                }

                if !extra_steers.is_empty() {
                    tool_results.push(format!(
                        "[实时用户插话/纠偏]\n{}\n请据此调整后续方向。",
                        extra_steers.join("\n")
                    ));
                }
                messages.push(LlmMessage {
                    role: "user".to_owned(),
                    text: tool_results.join("\n\n"),
                    image_jpeg_b64: None,
                });
            }

            Ok(BotRunReport {
                summary: format!("达到最大轮次上限（{max_turns}），未调用 finish"),
                restatement,
                llm_calls,
                ..Default::default()
            })
        })
    }
}

fn build_native_system_prompt(ctx: &BotRunContext) -> String {
    format!(
        "{}\n\n{}\n\n\
        ## 严格输出协议\n\
        每轮必须且仅输出一个 JSON 对象：\n\
        {{\"thought\":\"简短思考（首轮请先复述用户目标与最小改动）\",\"actions\":[{{\"tool\":\"...\",\"args\":{{...}}}}]}}\n\
        可用工具：\n\
        - list_files: {{\"path\"?: \"相对路径\", \"max_entries\"?: 100}}\n\
        - read_file: {{\"path\": \"相对路径\", \"max_bytes\"?: 32768}}\n\
        - grep_files: {{\"query\": \"关键字\", \"path\"?: \"相对路径\", \"max_matches\"?: 50}}\n\
        - write_file: {{\"path\": \"相对路径\", \"content\": \"完整文件内容\"}}（仅限写权限且在 write_scope 内）\n\
        - run_command: {{\"command\": \"命令\", \"timeout_secs\"?: 60}}\n\
        - read_skill: {{\"skill_id\": \"技能id\", \"rel_path\"?: \"子文件路径\"}}\n\
        - finish: {{\"summary\": \"总结\", \"files_changed\"?: [\"...\"], \"open_issues\"?: [\"...\"]}}（reviewer 审查结束时直接在参数顶层附带 \"approve\": true/false 与 \"issues\": [\"...\"]）",
        ctx.bot.system_prompt, ctx.skill_bundle
    )
}

async fn execute_tool_action(
    ctx: &BotRunContext,
    handle: &Arc<dyn CrewRuntimeHandle>,
    action: &ParsedToolAction,
) -> String {
    match action.tool.as_str() {
        "list_files" => {
            let rel = action
                .args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or(".");
            let max_entries = action
                .args
                .get("max_entries")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).min(MAX_LIST_ENTRIES))
                .unwrap_or(100);
            handle.emit_event(CrewEvent::new(
                "tool",
                Some(ctx.task.id.clone()),
                Some(ctx.bot.id.clone()),
                format!("list_files({rel})"),
            ));
            match tool_list_files(&ctx.workspace, rel, max_entries) {
                Ok(list) => list.join("\n"),
                Err(e) => format!("错误：{e}"),
            }
        }
        "read_file" => {
            let Some(rel) = action.args.get("path").and_then(Value::as_str) else {
                return "错误：read_file 缺少 path 参数".to_owned();
            };
            let max_bytes = action
                .args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).min(MAX_READ_BYTES))
                .unwrap_or(MAX_READ_BYTES);
            handle.emit_event(CrewEvent::new(
                "tool",
                Some(ctx.task.id.clone()),
                Some(ctx.bot.id.clone()),
                format!("read_file({rel})"),
            ));
            match tool_read_file(&ctx.workspace, rel, max_bytes) {
                Ok(text) => text,
                Err(e) => format!("错误：{e}"),
            }
        }
        "grep_files" => {
            let Some(query) = action.args.get("query").and_then(Value::as_str) else {
                return "错误：grep_files 缺少 query 参数".to_owned();
            };
            let rel = action
                .args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or(".");
            let max_matches = action
                .args
                .get("max_matches")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).min(MAX_GREP_MATCHES))
                .unwrap_or(MAX_GREP_MATCHES);
            handle.emit_event(CrewEvent::new(
                "tool",
                Some(ctx.task.id.clone()),
                Some(ctx.bot.id.clone()),
                format!("grep_files({query} in {rel})"),
            ));
            match tool_grep_files(&ctx.workspace, rel, query, max_matches) {
                Ok(lines) if lines.is_empty() => "未找到匹配项".to_owned(),
                Ok(lines) => lines.join("\n"),
                Err(e) => format!("错误：{e}"),
            }
        }
        "write_file" => {
            let Some(rel) = action.args.get("path").and_then(Value::as_str) else {
                return "错误：write_file 缺少 path 参数".to_owned();
            };
            let Some(content) = action.args.get("content").and_then(Value::as_str) else {
                return "错误：write_file 缺少 content 参数".to_owned();
            };
            handle.emit_event(CrewEvent::new(
                "tool",
                Some(ctx.task.id.clone()),
                Some(ctx.bot.id.clone()),
                format!("write_file({rel})"),
            ));
            match tool_write_file(ctx, rel, content) {
                Ok(bytes) => format!("已写入 {rel}（{bytes} 字节）"),
                Err(e) => format!("错误：{e}"),
            }
        }
        "run_command" => {
            let Some(cmd) = action.args.get("command").and_then(Value::as_str) else {
                return "错误：run_command 缺少 command 参数".to_owned();
            };
            if !ctx.bot.permissions.run_commands {
                return "错误：当前机器人没有 run_command 权限".to_owned();
            }
            if !ctx.bot.permissions.write_files && is_mutating_shell_command(cmd) {
                return "错误：只读机器人禁止执行可能修改文件或 git 状态的命令".to_owned();
            }
            let timeout = action
                .args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(ctx.command_timeout_secs);
            handle.emit_event(CrewEvent::new(
                "tool",
                Some(ctx.task.id.clone()),
                Some(ctx.bot.id.clone()),
                format!("run_command({})", cmd.chars().take(120).collect::<String>()),
            ));
            let cancel = handle.cancel_token();
            match run_shell_command(&ctx.workspace, cmd, timeout, &cancel).await {
                Ok(out) => format!(
                    "exit_code={:?}, timed_out={}, duration_ms={}\nstdout:\n{}\nstderr:\n{}",
                    out.exit_code, out.timed_out, out.duration_ms, out.stdout, out.stderr
                ),
                Err(e) => format!("错误：{e}"),
            }
        }
        "read_skill" => {
            let Some(skill_id) = action.args.get("skill_id").and_then(Value::as_str) else {
                return "错误：read_skill 缺少 skill_id 参数".to_owned();
            };
            let rel_path = action.args.get("rel_path").and_then(Value::as_str);
            handle.emit_event(CrewEvent::new(
                "tool",
                Some(ctx.task.id.clone()),
                Some(ctx.bot.id.clone()),
                format!("read_skill({skill_id}, {rel_path:?})"),
            ));
            match ctx.skill_library.read_skill_resource(skill_id, rel_path) {
                Ok(text) => text,
                Err(e) => format!("错误：{e}"),
            }
        }
        other => format!("错误：未知工具 `{other}`"),
    }
}

fn resolve_jailed_existing(workspace: &Path, rel: &str) -> Result<(String, PathBuf)> {
    let norm = normalize_rel_path(Path::new(rel)).map_err(|e| anyhow!(e))?;
    let canon_root = fs::canonicalize(workspace).context("无法解析工作区根目录")?;
    let target = if norm.is_empty() {
        canon_root.clone()
    } else {
        workspace.join(&norm)
    };
    let canon_target = fs::canonicalize(&target).with_context(|| format!("路径不存在：{rel}"))?;
    if !canon_target.starts_with(&canon_root) {
        bail!("拒绝访问工作区之外的路径：{rel}");
    }
    Ok((norm, canon_target))
}

fn tool_list_files(workspace: &Path, rel: &str, max_entries: usize) -> Result<Vec<String>> {
    let (_, root) = resolve_jailed_existing(workspace, rel)?;
    let canon_ws = fs::canonicalize(workspace)?;
    let mut out = Vec::new();
    walk_list(&canon_ws, &root, 0, max_entries, &mut out);
    Ok(out)
}

fn walk_list(ws: &Path, dir: &Path, depth: usize, max_entries: usize, out: &mut Vec<String>) {
    if depth > 6 || out.len() >= max_entries {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if out.len() >= max_entries {
            break;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if p.is_dir() {
            if SKIP_WALK_DIRS.contains(&name) {
                continue;
            }
            walk_list(ws, &p, depth + 1, max_entries, out);
        } else if let Ok(rel) = p.strip_prefix(ws) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn tool_read_file(workspace: &Path, rel: &str, max_bytes: usize) -> Result<String> {
    let (norm, target) = resolve_jailed_existing(workspace, rel)?;
    if is_sensitive_file_path(&norm) {
        bail!("安全策略拒绝读取敏感文件：{rel}");
    }
    let bytes = fs::read(&target).with_context(|| format!("读取文件失败：{rel}"))?;
    if bytes.len() > max_bytes {
        let mut s = String::from_utf8_lossy(&bytes[..max_bytes]).into_owned();
        s.push_str(&format!("\n...[已截断，总计 {} 字节]", bytes.len()));
        Ok(s)
    } else {
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn tool_grep_files(
    workspace: &Path,
    rel: &str,
    query: &str,
    max_matches: usize,
) -> Result<Vec<String>> {
    if query.is_empty() {
        bail!("grep_files 的 query 不能为空");
    }
    let (_, root) = resolve_jailed_existing(workspace, rel)?;
    let canon_ws = fs::canonicalize(workspace)?;
    let mut files = Vec::new();
    if root.is_file() {
        if let Ok(r) = root.strip_prefix(&canon_ws) {
            files.push(r.to_string_lossy().replace('\\', "/"));
        }
    } else {
        walk_list(&canon_ws, &root, 0, 500, &mut files);
    }

    let mut matches = Vec::new();
    for f in files {
        if matches.len() >= max_matches {
            break;
        }
        if is_sensitive_file_path(&f) {
            continue;
        }
        let full = canon_ws.join(&f);
        let Ok(bytes) = fs::read(&full) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            if line.contains(query) {
                matches.push(format!("{f}:{}:{}", idx + 1, line.trim()));
                if matches.len() >= max_matches {
                    break;
                }
            }
        }
    }
    Ok(matches)
}

fn tool_write_file(ctx: &BotRunContext, rel: &str, content: &str) -> Result<usize> {
    if !ctx.bot.permissions.write_files {
        bail!("当前机器人没有写文件权限");
    }
    if ctx.mode != AgentMode::Drive {
        bail!("当前非 Drive 模式，仅允许预览/计划，禁止真实写入");
    }
    let norm = normalize_rel_path(Path::new(rel)).map_err(|e| anyhow!(e))?;
    if norm.is_empty() || norm == ".git" || norm.starts_with(".git/") {
        bail!("禁止写入工作区根目录或 .git 目录：{rel}");
    }
    if !path_in_scope(Path::new(&norm), &ctx.task.write_scope) {
        bail!("路径 `{norm}` 不在任务可写范围 write_scope 内");
    }
    if !ctx.locks.is_held_by(&ctx.task.id, Path::new(&norm)) {
        bail!("当前任务未持有 `{norm}` 的写锁");
    }

    let canon_ws = fs::canonicalize(&ctx.workspace)?;
    let target = canon_ws.join(&norm);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
        let canon_parent = fs::canonicalize(parent)?;
        if !canon_parent.starts_with(&canon_ws) {
            bail!("拒绝通过符号链接写入工作区之外：{rel}");
        }
    }
    if target.exists() {
        let canon_target = fs::canonicalize(&target)?;
        if !canon_target.starts_with(&canon_ws) {
            bail!("拒绝通过符号链接覆写工作区之外的文件：{rel}");
        }
    }

    fs::write(&target, content.as_bytes()).with_context(|| format!("写入文件失败：{rel}"))?;
    Ok(content.len())
}

/// Scripted offline [`BotRunner`] for deterministic unit and integration tests.
pub type MockHandler =
    Box<dyn Fn(BotRunContext, Arc<dyn CrewRuntimeHandle>) -> Pin<Box<dyn Future<Output = Result<BotRunReport>> + Send>> + Send + Sync>;

/// Mock runner that pops scripted handlers from a FIFO queue (or falls back to a default).
pub struct MockBotRunner {
    handlers: Mutex<VecDeque<MockHandler>>,
}

impl Default for MockBotRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBotRunner {
    pub fn new() -> Self {
        Self {
            handlers: Mutex::new(VecDeque::new()),
        }
    }

    pub fn push<F, Fut>(&self, f: F)
    where
        F: Fn(BotRunContext, Arc<dyn CrewRuntimeHandle>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<BotRunReport>> + Send + 'static,
    {
        let boxed: MockHandler = Box::new(move |ctx, handle| Box::pin(f(ctx, handle)));
        self.handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(boxed);
    }
}

impl BotRunner for MockBotRunner {
    fn run_turn<'a>(
        &'a self,
        ctx: BotRunContext,
        handle: Arc<dyn CrewRuntimeHandle>,
    ) -> Pin<Box<dyn Future<Output = Result<BotRunReport>> + Send + 'a>> {
        let handler = self
            .handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        match handler {
            Some(h) => h(ctx, handle),
            None => Box::pin(async {
                Ok(BotRunReport {
                    summary: "mock default ok".to_owned(),
                    ..Default::default()
                })
            }),
        }
    }
}

#[cfg(test)]
mod tool_tests {
    use super::*;
    use crate::crew::locks::FileLockTable;

    fn make_ctx(
        workspace: &Path,
        write_scope: Vec<&str>,
        write_files: bool,
        mode: AgentMode,
    ) -> (BotRunContext, Arc<FileLockTable>) {
        let locks = Arc::new(FileLockTable::new());
        let ctx = BotRunContext {
            bot: crate::crew::bot::BotSpec {
                permissions: crate::crew::bot::BotPermissions {
                    write_files,
                    run_commands: true,
                },
                ..Default::default()
            },
            task: crate::crew::types::CrewTask {
                id: "t1".to_owned(),
                write_scope: write_scope.into_iter().map(PathBuf::from).collect(),
                ..Default::default()
            },
            workspace: workspace.to_path_buf(),
            mode,
            base_llm: LlmConfig::default(),
            skill_bundle: String::new(),
            initial_prompt: String::new(),
            max_turns: 4,
            command_timeout_secs: 10,
            skill_library: Arc::new(crate::crew::skills_md::SkillLibrary::default()),
            locks: locks.clone(),
        };
        (ctx, locks)
    }

    #[test]
    fn write_tool_enforces_scope_lock_permissions_and_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();

        let (ctx, locks) = make_ctx(ws, vec!["src_out"], true, AgentMode::Drive);
        assert!(tool_write_file(&ctx, "src_out/a.txt", "hi").is_err());
        assert!(locks.try_acquire("t1", &ctx.task.write_scope));
        assert!(tool_write_file(&ctx, "src_out/a.txt", "hi").is_ok());
        assert_eq!(fs::read_to_string(ws.join("src_out/a.txt")).unwrap(), "hi");
        assert!(tool_write_file(&ctx, "src_out/../escape.txt", "x").is_err());
        assert!(tool_write_file(&ctx, "src/foobar.rs", "x").is_err());

        let (ctx2, _l2) = make_ctx(ws, vec!["src_out"], true, AgentMode::Guide);
        assert!(tool_write_file(&ctx2, "src_out/b.txt", "x").is_err());

        let (ctx3, _l3) = make_ctx(ws, vec!["src_out"], true, AgentMode::DryRun);
        assert!(tool_write_file(&ctx3, "src_out/b.txt", "x").is_err());

        let (ctx4, _l4) = make_ctx(ws, vec!["src_out"], false, AgentMode::Drive);
        assert!(tool_write_file(&ctx4, "src_out/b.txt", "x").is_err());

        let (ctx5, locks5) = make_ctx(ws, vec!["."], true, AgentMode::Drive);
        assert!(locks5.try_acquire("t1", &ctx5.task.write_scope));
        assert!(tool_write_file(&ctx5, ".git/config", "x").is_err());
    }

    #[test]
    fn read_tool_rejects_secret_files_and_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        fs::write(ws.join(".env"), "KEY=supersecret").unwrap();
        fs::write(ws.join("api.key"), "secret").unwrap();
        fs::write(ws.join("ok.txt"), "hello").unwrap();

        assert!(tool_read_file(ws, ".env", 1024).is_err());
        assert!(tool_read_file(ws, "api.key", 1024).is_err());
        assert!(tool_read_file(ws, "ok.txt", 1024).is_ok());
        assert!(tool_read_file(ws, "../outside.txt", 1024).is_err());
    }

    #[tokio::test]
    async fn read_only_bot_run_command_blocks_mutating_shell() {
        let tmp = tempfile::tempdir().unwrap();
        struct DummyHandle;
        impl CrewRuntimeHandle for DummyHandle {
            fn is_stopped(&self) -> bool { false }
            fn cancel_token(&self) -> tokio_util::sync::CancellationToken { tokio_util::sync::CancellationToken::new() }
            fn wait_if_paused<'a>(&'a self) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> { Box::pin(async { true }) }
            fn drain_steering(&self, _bot_id: &str) -> Vec<String> { Vec::new() }
            fn record_llm_call(&self, _count: u64) -> Result<(), String> { Ok(()) }
            fn emit_event(&self, _event: CrewEvent) {}
        }
        let (mut ctx, _l) = make_ctx(tmp.path(), vec![], false, AgentMode::Drive);
        ctx.bot.permissions.run_commands = true;
        let handle: Arc<dyn CrewRuntimeHandle> = Arc::new(DummyHandle);
        let action = ParsedToolAction {
            tool: "run_command".to_owned(),
            args: json!({"command": "echo bad > hacked.txt"}),
        };
        let out = execute_tool_action(&ctx, &handle, &action).await;
        assert!(out.contains("只读机器人"), "unexpected output: {out}");
        assert!(!tmp.path().join("hacked.txt").exists());
    }
}

#[cfg(test)]
mod game_mode_budget_tests {
    use super::*;

    #[test]
    fn bot_llm_config_disables_realtime_game_token_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let base = LlmConfig {
            realtime_game_mode: true,
            ..LlmConfig::default()
        };
        let ctx = BotRunContext {
            bot: crate::crew::bot::default_bot_roster().into_iter().find(|b| b.id == "builder").unwrap(),
            task: crate::crew::types::CrewTask::from_goal("t"),
            workspace: tmp.path().to_path_buf(),
            mode: crate::llm::AgentMode::Drive,
            base_llm: base,
            skill_bundle: String::new(),
            initial_prompt: String::new(),
            max_turns: 4,
            command_timeout_secs: 30,
            skill_library: std::sync::Arc::new(crate::crew::skills_md::SkillLibrary::discover(tmp.path(), &[], false)),
            locks: std::sync::Arc::new(crate::crew::locks::FileLockTable::default()),
        };
        let cfg = build_bot_llm_config(&ctx).unwrap();
        assert!(!cfg.realtime_game_mode, "crew bot must not cap tokens with game mode");
    }
}
