//! Deterministic live session control directive parser (`pause`, `resume`, `stop`, `status`,
//! `@bot <msg>`, and free-form global steering).

use crate::crew::bot::BotSpec;

/// Parsed user control directive from [`crate::crew::CrewOrchestrator::steer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlDirective {
    Pause,
    Resume,
    Stop,
    Status,
    Targeted { bot_id: String, message: String },
    Steer { message: String },
}

/// Pure deterministic parser for live user steering input.
///
/// Recognizes:
/// - Pause: `pause`, `/pause`, `暂停`, `先暂停`, `先停一下`
/// - Resume: `resume`, `/resume`, `继续`, `恢复`, `接着干`
/// - Stop: `stop`, `/stop`, `停止`, `全部停止`, `急停`
/// - Status: `status`, `/status`, `进度`, `汇报进度`
/// - Targeted: `@<bot_id or Chinese alias> <message>`
/// - Otherwise: global `Steer`
pub fn parse_control_directive(text: &str, roster: &[BotSpec]) -> ControlDirective {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "pause" | "/pause" | "暂停" | "先暂停" | "先停一下"
    ) || lower.starts_with("/pause ")
    {
        return ControlDirective::Pause;
    }

    if matches!(
        lower.as_str(),
        "resume" | "/resume" | "继续" | "恢复" | "接着干"
    ) || lower.starts_with("/resume ")
    {
        return ControlDirective::Resume;
    }

    if matches!(
        lower.as_str(),
        "stop" | "/stop" | "停止" | "全部停止" | "急停"
    ) || lower.starts_with("/stop ")
    {
        return ControlDirective::Stop;
    }

    if matches!(
        lower.as_str(),
        "status" | "/status" | "进度" | "汇报进度"
    ) || lower.starts_with("/status ")
    {
        return ControlDirective::Status;
    }

    if let Some(after_at) = trimmed.strip_prefix('@') {
        let mut parts = after_at.splitn(2, char::is_whitespace);
        let raw_target = parts.next().unwrap_or("").trim();
        let rest = parts.next().unwrap_or("").trim();
        if let Some(bot_id) = resolve_bot_alias(raw_target, roster) {
            return ControlDirective::Targeted {
                bot_id,
                message: rest.to_owned(),
            };
        }
    }

    ControlDirective::Steer {
        message: trimmed.to_owned(),
    }
}

fn resolve_bot_alias(raw: &str, roster: &[BotSpec]) -> Option<String> {
    let key = raw.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let mapped = match key.as_str() {
        "规划" | "主控" | "主控规划" | "planner" => Some("planner"),
        "开发" | "开发执行" | "builder" => Some("builder"),
        "审查" | "独立审查" | "reviewer" => Some("reviewer"),
        "验收" | "独立验收" | "verifier" => Some("verifier"),
        "治理" | "看门狗" | "工程治理" | "governor" => Some("governor"),
        "调研" | "代码调研" | "researcher" => Some("researcher"),
        _ => None,
    };
    if let Some(id) = mapped {
        return Some(id.to_owned());
    }
    for bot in roster {
        if bot.id.eq_ignore_ascii_case(&key) || bot.name.eq_ignore_ascii_case(raw.trim()) {
            return Some(bot.id.clone());
        }
    }
    None
}
