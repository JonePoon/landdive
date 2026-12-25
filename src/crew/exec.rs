//! Safe subprocess executor (with process-tree cleanup) and scripted acceptance verdict evaluation.

use std::{
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::{
    crew::types::{AcceptanceSpec, Verdict, VerdictRecord},
    llm::safety::check_dangerous_with_options,
    policy::record_audit,
    process::{ProcessTree, command},
};

const HEAD_KEEP_BYTES: usize = 16 * 1024;
const TAIL_KEEP_BYTES: usize = 48 * 1024;
const MAX_CAPTURE_BYTES: usize = HEAD_KEEP_BYTES + TAIL_KEEP_BYTES;
const EVIDENCE_EXCERPT_CHARS: usize = 1200;

/// Result of running a shell command inside a workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutcome {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

/// Check whether `cmd` is blocked as a dangerous / irreversible / outward-facing shell command.
///
/// Combines [`crate::llm::safety::check_dangerous_with_options`] with engineering-specific
/// guardrails (`git push`, `git reset --hard`, `git clean -fd`, etc.).
pub fn check_dangerous_shell_command(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let synthetic = json!({
        "type": "computer.text",
        "text": trimmed,
    });
    if let Some((title, _detail)) = check_dangerous_with_options(&synthetic, "", false) {
        return Some(title);
    }

    let lower = trimmed.to_ascii_lowercase();
    const BLOCKED_SUBSTRINGS: &[(&str, &str)] = &[
        ("git push", "禁止自动执行 git push（外发操作必须由用户亲自发起）"),
        ("git reset --hard", "禁止自动执行 git reset --hard（不可逆丢弃变更）"),
        ("git clean -f", "禁止自动执行 git clean -f（不可逆删除未跟踪文件）"),
        ("rm -rf /", "禁止破坏性删除根目录"),
        ("del /s", "禁止递归强制删除"),
        ("format c:", "禁止格式化磁盘"),
        ("taskkill", "禁止在编排器内强制结束外部进程"),
    ];
    for (needle, reason) in BLOCKED_SUBSTRINGS {
        if lower.contains(needle) {
            return Some((*reason).to_owned());
        }
    }
    None
}

/// Heuristic check for shell commands that mutate workspace files or git state.
///
/// Used to guard read-only bots (`write_files == false`) before executing `run_command`.
pub fn is_mutating_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Redirection operators (`>`, `>>`, `1>`, `2>`) outside of `2>&1`
    let cleaned = trimmed
        .replace("2>&1", "")
        .replace("1>&2", "")
        .replace(">&2", "")
        .replace(">&1", "");
    if cleaned.contains('>') {
        return true;
    }

    let lower = trimmed.to_ascii_lowercase();
    let padded = format!(" {lower} ");
    const MUTATING_TOKENS: &[&str] = &[
        " rm ",
        " del ",
        " erase ",
        " rmdir ",
        " rd ",
        " mv ",
        " move ",
        " cp ",
        " copy ",
        " xcopy ",
        " robocopy ",
        " mkdir ",
        " md ",
        " touch ",
        " tee ",
        " chmod ",
        " chown ",
        " sed -i",
        " perl -i",
        " git commit",
        " git checkout",
        " git switch",
        " git apply",
        " git am",
        " git merge",
        " git rebase",
        " git reset",
        " git cherry-pick",
        " git push",
        " git pull",
        " git stash",
        " git clean",
        " git add",
        " cargo clean",
        " cargo fix",
        " npm install",
        " pnpm install",
        " yarn add",
        " pip install",
        " set-content ",
        " out-file ",
        " add-content ",
        " remove-item ",
        " new-item ",
    ];
    MUTATING_TOKENS.iter().any(|tok| padded.contains(tok))
}

/// Truncate captured output keeping up to 16KB from the head and 48KB from the tail.
pub fn truncate_head_tail(bytes: &[u8]) -> String {
    if bytes.len() <= MAX_CAPTURE_BYTES {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let head = String::from_utf8_lossy(&bytes[..HEAD_KEEP_BYTES]);
    let tail_start = bytes.len().saturating_sub(TAIL_KEEP_BYTES);
    let tail = String::from_utf8_lossy(&bytes[tail_start..]);
    let omitted = bytes.len() - HEAD_KEEP_BYTES - TAIL_KEEP_BYTES;
    format!("{head}\n...[已截断 {omitted} 字节]...\n{tail}")
}

/// Run a shell command in `workspace` with process-tree isolation, timeout, and cancellation.
pub async fn run_shell_command(
    workspace: &Path,
    cmd_str: &str,
    timeout_secs: u64,
    cancel: &CancellationToken,
) -> Result<ExecOutcome, String> {
    if let Some(reason) = check_dangerous_shell_command(cmd_str) {
        record_audit("crew", "run_command", cmd_str, false, &reason);
        return Err(format!("命令被安全策略拦截：{reason}"));
    }

    let started = Instant::now();
    let mut cmd = if cfg!(windows) {
        let mut c = command("cmd.exe");
        c.args(["/D", "/S", "/C", cmd_str]);
        c
    } else {
        let mut c = command("sh");
        c.args(["-c", cmd_str]);
        c
    };
    let out_file = tempfile::NamedTempFile::new()
        .map_err(|e| format!("创建 stdout 临时文件失败：{e}"))?;
    let err_file = tempfile::NamedTempFile::new()
        .map_err(|e| format!("创建 stderr 临时文件失败：{e}"))?;
    let out_stdio = out_file
        .reopen()
        .map_err(|e| format!("打开 stdout 临时文件失败：{e}"))?;
    let err_stdio = err_file
        .reopen()
        .map_err(|e| format!("打开 stderr 临时文件失败：{e}"))?;

    cmd.current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_stdio))
        .stderr(Stdio::from(err_stdio));

    let mut tree = ProcessTree::spawn(&mut cmd)
        .map_err(|e| format!("启动子进程失败：{e}"))?;

    let timeout_dur = Duration::from_secs(timeout_secs.max(1));
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exit_code = None;

    tokio::select! {
        res = tokio::time::timeout(timeout_dur, tree.wait()) => {
            match res {
                Ok(Ok(status)) => {
                    exit_code = status.code();
                }
                Ok(Err(err)) => {
                    tree.terminate(Duration::from_millis(500)).await;
                    return Err(format!("等待子进程失败：{err}"));
                }
                Err(_) => {
                    timed_out = true;
                    tree.terminate(Duration::from_millis(500)).await;
                }
            }
        }
        _ = cancel.cancelled() => {
            cancelled = true;
            tree.terminate(Duration::from_millis(500)).await;
        }
    }

    drop(tree);
    let stdout_bytes = std::fs::read(out_file.path()).unwrap_or_default();
    let stderr_bytes = std::fs::read(err_file.path()).unwrap_or_default();

    Ok(ExecOutcome {
        exit_code,
        timed_out,
        cancelled,
        stdout: truncate_head_tail(&stdout_bytes),
        stderr: truncate_head_tail(&stderr_bytes),
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// Parse passed test count from Rust (`cargo test`) or Python (`pytest`) output.
pub fn parse_passed_tests(output: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut found = false;

    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        // Rust: `test result: ok. 12 passed; 0 failed; ...`
        if lower.contains("test result:")
            && let Some(idx) = lower.find(" passed")
        {
            let before = lower[..idx].trim_end();
            if let Some(num_str) = before.split_whitespace().last()
                && let Ok(n) = num_str.parse::<u64>()
            {
                total = total.saturating_add(n);
                found = true;
                continue;
            }
        }
        // Pytest: `=== 5 passed in 0.12s ===` or `no tests ran in 0.01s`
        if lower.contains("no tests ran") || lower.contains("collected 0 items") {
            found = true;
            continue;
        }
        if (lower.contains(" passed") && (lower.contains(" in ") || lower.contains("===")))
            && let Some(idx) = lower.find(" passed")
        {
            let before = lower[..idx].trim_end();
            if let Some(num_str) = before.split_whitespace().last()
                && let Ok(n) = num_str.parse::<u64>()
            {
                total = total.saturating_add(n);
                found = true;
            }
        }
    }

    found.then_some(total)
}

fn looks_like_test_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("cargo test")
        || lower.contains("pytest")
        || lower.contains("npm test")
        || lower.contains("pnpm test")
        || lower.contains("yarn test")
        || lower.contains("go test")
        || lower.contains("unittest")
        || lower.contains("jest")
        || lower.contains("vitest")
}

/// Pure evaluation function converting a command's execution result into a [`VerdictRecord`].
pub fn evaluate_command_result(
    cmd: &str,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: &str,
    stderr: &str,
    min_tests: Option<usize>,
) -> VerdictRecord {
    let name = "acceptance";
    let duration_ms = 0;
    let combined = if stderr.trim().is_empty() {
        stdout.to_owned()
    } else if stdout.trim().is_empty() {
        stderr.to_owned()
    } else {
        format!("{stdout}\n--- stderr ---\n{stderr}")
    };
    let excerpt: String = combined.trim().chars().take(EVIDENCE_EXCERPT_CHARS).collect();
    let passed_tests = parse_passed_tests(&combined);

    if timed_out {
        return VerdictRecord {
            name: name.to_owned(),
            verdict: Verdict::Blocked,
            command: cmd.to_owned(),
            exit_code,
            duration_ms,
            passed_tests,
            evidence_excerpt: excerpt,
            reason: "验收命令执行超时，进程树已终止".to_owned(),
        };
    }

    if exit_code != Some(0) {
        return VerdictRecord {
            name: name.to_owned(),
            verdict: Verdict::Fail,
            command: cmd.to_owned(),
            exit_code,
            duration_ms,
            passed_tests,
            evidence_excerpt: excerpt,
            reason: format!("验收命令返回非零退出码：{exit_code:?}"),
        };
    }

    let is_test_cmd = looks_like_test_command(cmd);
    let required_min = min_tests.unwrap_or(if is_test_cmd { 1 } else { 0 });

    if is_test_cmd
        && required_min > 0
        && let Some(passed) = passed_tests
        && (passed as usize) < required_min
    {
        return VerdictRecord {
            name: name.to_owned(),
            verdict: Verdict::NotVerified,
            command: cmd.to_owned(),
            exit_code,
            duration_ms,
            passed_tests: Some(passed),
            evidence_excerpt: excerpt,
            reason: format!(
                "测试通过数为 {passed}（要求至少 {required_min} 条），0 用例或用例不足不算通过"
            ),
        };
    }

    let reason = match passed_tests {
        Some(n) => format!("命令退出码 0，解析到 {n} 条测试用例通过"),
        None => "命令退出码 0（非测试框架输出，未解析到测试条数）".to_owned(),
    };

    VerdictRecord {
        name: name.to_owned(),
        verdict: Verdict::Pass,
        command: cmd.to_owned(),
        exit_code,
        duration_ms,
        passed_tests,
        evidence_excerpt: excerpt,
        reason,
    }
}

/// Execute a single [`AcceptanceSpec`] inside `workspace` and return its [`VerdictRecord`].
pub async fn run_acceptance(
    workspace: &Path,
    spec: &AcceptanceSpec,
    default_timeout_secs: u64,
    cancel: &CancellationToken,
) -> VerdictRecord {
    let cmd = spec.command.trim();
    if cmd.is_empty() {
        return VerdictRecord {
            name: spec.name.clone(),
            verdict: Verdict::NotVerified,
            command: String::new(),
            exit_code: None,
            duration_ms: 0,
            passed_tests: None,
            evidence_excerpt: String::new(),
            reason: "验收命令为空，无法验证".to_owned(),
        };
    }
    if let Some(reason) = check_dangerous_shell_command(cmd) {
        record_audit("crew", "acceptance", cmd, false, &reason);
        return VerdictRecord {
            name: spec.name.clone(),
            verdict: Verdict::Blocked,
            command: cmd.to_owned(),
            exit_code: None,
            duration_ms: 0,
            passed_tests: None,
            evidence_excerpt: String::new(),
            reason: format!("验收命令被安全策略拦截：{reason}"),
        };
    }

    let timeout_secs = spec.timeout_secs.unwrap_or(default_timeout_secs);
    match run_shell_command(workspace, cmd, timeout_secs, cancel).await {
        Ok(outcome) => {
            if outcome.cancelled {
                VerdictRecord {
                    name: spec.name.clone(),
                    verdict: Verdict::Blocked,
                    command: cmd.to_owned(),
                    exit_code: outcome.exit_code,
                    duration_ms: outcome.duration_ms,
                    passed_tests: None,
                    evidence_excerpt: String::new(),
                    reason: "验收被用户停止/取消".to_owned(),
                }
            } else {
                let mut vr = evaluate_command_result(
                    cmd,
                    outcome.exit_code,
                    outcome.timed_out,
                    &outcome.stdout,
                    &outcome.stderr,
                    spec.min_tests,
                );
                vr.name = spec.name.clone();
                vr.duration_ms = outcome.duration_ms;
                vr
            }
        }
        Err(err) => VerdictRecord {
            name: spec.name.clone(),
            verdict: Verdict::Blocked,
            command: cmd.to_owned(),
            exit_code: None,
            duration_ms: 0,
            passed_tests: None,
            evidence_excerpt: String::new(),
            reason: err,
        },
    }
}
