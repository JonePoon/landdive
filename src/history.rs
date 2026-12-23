//! 持久化任务历史存储（`%LOCALAPPDATA%\landdive\history.jsonl` / `$XDG_STATE_HOME/landdive/history.jsonl`）。
//!
//! 每次 Agent 任务结束后以 JSONL 追加落盘，自动进行密钥脱敏与上限轮转（保留最新 500 条），
//! 并支持倒序分页加载、损坏行容错跳过以及一键清空。
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{config::default_state_dir, llm::config::redact_secret};

/// 历史文件最多保留的任务记录条数（超出后自动截断淘汰最旧记录）。
pub const MAX_HISTORY_RECORDS: usize = 500;

/// 历史文件默认文件名。
pub const HISTORY_FILE_NAME: &str = "history.jsonl";

/// 进程内写锁，确保追加/轮转/清空操作并发安全且不交错损坏文件。
static HISTORY_LOCK: Mutex<()> = Mutex::new(());

/// 单次 Agent 任务的最终结束状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskOutcome {
    Completed,
    Stopped,
    Failed,
}

/// 单条持久化任务执行记录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub timestamp_unix: u64,
    pub goal: String,
    pub model: String,
    pub mode: String,
    pub outcome: TaskOutcome,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: f64,
    pub duration_ms: u64,
    pub summary: String,
}

/// 返回当前 Unix 秒级时间戳。
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 返回默认的任务历史 JSONL 文件路径（位于 `default_state_dir()/history.jsonl`）。
pub fn history_path() -> Option<PathBuf> {
    default_state_dir().map(|d| d.join(HISTORY_FILE_NAME))
}

/// 对任务记录进行落盘前脱敏与数值清洗（绝不留存明文 API Key 或非有限浮点数）。
fn sanitize_record(mut record: TaskRecord) -> TaskRecord {
    record.goal = redact_secret(&record.goal, None);
    record.summary = redact_secret(&record.summary, None);
    if !record.estimated_cost_usd.is_finite() || record.estimated_cost_usd < 0.0 {
        record.estimated_cost_usd = 0.0;
    }
    record
}

/// 将单条任务记录追加写入默认历史文件。
///
/// 写盘前自动对 `goal` 与 `summary` 脱敏，超出 [`MAX_HISTORY_RECORDS`] 时自动截断保留最新记录；
/// 任何文件系统错误都会被安全吞掉，绝不 panic。
pub fn record_task(record: TaskRecord) {
    let Some(path) = history_path() else {
        return;
    };
    record_task_to_path(&path, record);
}

/// 将单条任务记录写入指定 JSONL 路径（带自动脱敏与 [`MAX_HISTORY_RECORDS`] 上限轮转，绝不 panic）。
pub fn record_task_to_path(path: &Path, record: TaskRecord) {
    let _ = record_task_to_path_inner(path, record, MAX_HISTORY_RECORDS);
}

fn record_task_to_path_inner(path: &Path, record: TaskRecord, max_records: usize) -> Result<()> {
    if max_records == 0 {
        return Ok(());
    }
    let clean = sanitize_record(record);
    let serialized = serde_json::to_string(&clean).context("Failed to serialize TaskRecord")?;

    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("Creating history directory {}", parent.display()))?;

    let existing_raw = match fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| format!("Reading history file {}", path.display()));
        }
    };

    if let Some(content) = existing_raw {
        let non_empty_lines: Vec<&str> = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();

        if non_empty_lines.len() >= max_records {
            // 超过上限时仅保留最新 max_records 条记录并原子替换文件。
            let keep_existing = max_records.saturating_sub(1);
            let start = non_empty_lines.len().saturating_sub(keep_existing);
            let mut buf = String::with_capacity(content.len().min(256 * 1024) + serialized.len() + 2);
            for line in &non_empty_lines[start..] {
                buf.push_str(line);
                buf.push('\n');
            }
            buf.push_str(&serialized);
            buf.push('\n');
            return atomic_write_file(parent, path, buf.as_bytes());
        }

        // 未达上限且原文件非空时，确保上一行有换行符再追加写入。
        let needs_leading_newline = !content.is_empty() && !content.ends_with('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("Opening history file {} for append", path.display()))?;
        if needs_leading_newline {
            file.write_all(b"\n")?;
        }
        file.write_all(serialized.as_bytes())?;
        file.write_all(b"\n")?;
        return Ok(());
    }

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Creating history file {}", path.display()))?;
    file.write_all(serialized.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

fn atomic_write_file(parent: &Path, target: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("Creating temporary history file in {}", parent.display()))?;
    temp.write_all(bytes)
        .with_context(|| format!("Writing temporary history file for {}", target.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("Syncing temporary history file for {}", target.display()))?;
    temp.persist(target)
        .map_err(|e| e.error)
        .with_context(|| format!("Replacing history file {}", target.display()))?;
    Ok(())
}

/// 从默认历史文件读取最新在前的至多 `limit` 条记录（容错跳过损坏行，绝不 panic）。
pub fn load_recent(limit: usize) -> Vec<TaskRecord> {
    if limit == 0 {
        return Vec::new();
    }
    let Some(path) = history_path() else {
        return Vec::new();
    };
    load_recent_from_path(&path, limit)
}

/// 从指定 JSONL 路径读取最新在前的至多 `limit` 条记录（容错跳过损坏行，绝不 panic）。
pub fn load_recent_from_path(path: &Path, limit: usize) -> Vec<TaskRecord> {
    if limit == 0 {
        return Vec::new();
    }
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };

    let mut records = Vec::with_capacity(limit.min(64));
    for line in content.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<TaskRecord>(trimmed) {
            records.push(record);
            if records.len() >= limit {
                break;
            }
        }
    }
    records
}

/// 删除/清空默认任务历史文件（文件不存在时视为成功）。
pub fn clear_all() -> Result<()> {
    let Some(path) = history_path() else {
        return Ok(());
    };
    clear_path(&path)
}

/// 删除/清空指定路径的任务历史文件（文件不存在时幂等返回 `Ok(())`）。
pub fn clear_path(path: &Path) -> Result<()> {
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("Removing history file {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(idx: u64, goal: &str, summary: &str, outcome: TaskOutcome) -> TaskRecord {
        TaskRecord {
            timestamp_unix: 1_700_000_000 + idx,
            goal: goal.to_owned(),
            model: "gpt-4o".to_owned(),
            mode: "Drive".to_owned(),
            outcome,
            steps: (idx % 10 + 1) as u32,
            input_tokens: 100 * idx,
            output_tokens: 25 * idx,
            estimated_cost_usd: 0.001 * idx as f64,
            duration_ms: 500 * idx,
            summary: summary.to_owned(),
        }
    }

    #[test]
    fn load_recent_returns_newest_first_and_respects_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.jsonl");

        record_task_to_path(&path, sample_record(1, "任务1", "完成1", TaskOutcome::Completed));
        record_task_to_path(&path, sample_record(2, "任务2", "停止2", TaskOutcome::Stopped));
        record_task_to_path(&path, sample_record(3, "任务3", "失败3", TaskOutcome::Failed));

        assert!(load_recent_from_path(&path, 0).is_empty());

        let top2 = load_recent_from_path(&path, 2);
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].goal, "任务3");
        assert_eq!(top2[0].outcome, TaskOutcome::Failed);
        assert_eq!(top2[1].goal, "任务2");
        assert_eq!(top2[1].outcome, TaskOutcome::Stopped);

        let all = load_recent_from_path(&path, 10);
        assert_eq!(all.len(), 3);
        assert_eq!(all[2].goal, "任务1");
        assert_eq!(all[2].outcome, TaskOutcome::Completed);
        Ok(())
    }

    #[test]
    fn record_task_rotates_and_caps_at_max_history_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.jsonl");

        let total = (MAX_HISTORY_RECORDS + 25) as u64;
        for i in 1..=total {
            record_task_to_path(
                &path,
                sample_record(i, &format!("goal-{i}"), &format!("sum-{i}"), TaskOutcome::Completed),
            );
        }

        let loaded = load_recent_from_path(&path, MAX_HISTORY_RECORDS + 100);
        assert_eq!(loaded.len(), MAX_HISTORY_RECORDS);
        assert_eq!(loaded[0].goal, format!("goal-{total}"));
        assert_eq!(
            loaded[MAX_HISTORY_RECORDS - 1].goal,
            format!("goal-{}", total - MAX_HISTORY_RECORDS as u64 + 1)
        );
        Ok(())
    }

    #[test]
    fn load_recent_skips_corrupted_and_blank_lines_gracefully() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.jsonl");

        let rec1 = serde_json::to_string(&sample_record(
            1,
            "有效记录1",
            "ok",
            TaskOutcome::Completed,
        ))?;
        let rec2 = serde_json::to_string(&sample_record(
            2,
            "有效记录2",
            "stopped",
            TaskOutcome::Stopped,
        ))?;
        let payload = format!(
            "\n{rec1}\nnot-valid-json\n{{\"timestamp_unix\": 123}}\n   \n{rec2}\n{{\"truncated\": true"
        );
        fs::write(&path, payload)?;

        let loaded = load_recent_from_path(&path, 10);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].goal, "有效记录2");
        assert_eq!(loaded[1].goal, "有效记录1");

        // 在末尾无换行符的已有文件上继续追加，仍能正常解析新记录。
        record_task_to_path(&path, sample_record(3, "有效记录3", "ok3", TaskOutcome::Completed));
        let loaded_after = load_recent_from_path(&path, 10);
        assert_eq!(loaded_after.len(), 3);
        assert_eq!(loaded_after[0].goal, "有效记录3");
        Ok(())
    }

    #[test]
    fn record_task_redacts_secrets_and_sanitizes_non_finite_cost() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.jsonl");

        let fake_sk = concat!("sk-", "test1234567890");
        let fake_aiza = concat!("AIza", "SySecretToken999999");
        let mut rec = sample_record(
            1,
            &format!("用 {fake_sk} 和 Bearer tok_abcdef987654 登录"),
            &format!("请求 https://api.example.com?api_key={fake_aiza} 失败"),
            TaskOutcome::Failed,
        );
        rec.estimated_cost_usd = f64::NAN;
        record_task_to_path(&path, rec);

        let raw = fs::read_to_string(&path)?;
        assert!(!raw.contains(fake_sk), "raw leaked sk-: {raw}");
        assert!(!raw.contains("tok_abcdef987654"), "raw leaked Bearer: {raw}");
        assert!(!raw.contains(fake_aiza), "raw leaked api_key: {raw}");
        assert!(raw.contains("[REDACTED]"), "expected redaction marker: {raw}");

        let loaded = load_recent_from_path(&path, 5);
        assert_eq!(loaded.len(), 1);
        assert!(!loaded[0].goal.contains(fake_sk));
        assert!(!loaded[0].summary.contains(fake_aiza));
        assert_eq!(loaded[0].estimated_cost_usd, 0.0);
        Ok(())
    }

    #[test]
    fn clear_path_deletes_history_and_is_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.jsonl");

        record_task_to_path(&path, sample_record(1, "清理测试", "done", TaskOutcome::Completed));
        assert_eq!(load_recent_from_path(&path, 5).len(), 1);

        clear_path(&path)?;
        assert!(!path.exists());
        assert!(load_recent_from_path(&path, 5).is_empty());

        // 二次清空不存在的文件应幂等成功。
        clear_path(&path)?;
        Ok(())
    }

    #[test]
    fn history_path_uses_history_jsonl_filename() {
        if let Some(path) = history_path() {
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(HISTORY_FILE_NAME)
            );
        }
    }
}
