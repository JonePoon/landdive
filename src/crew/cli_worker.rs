//! External CLI worker adapters (`CodexCli`, `ClaudeCli`, `PiCli`).
//!
//! Verified CLI flags on this host:
//! - `codex exec`: supports `-C/--cd <DIR>`, `-s/--sandbox <SANDBOX_MODE>`, `-m/--model <MODEL>`, and `[PROMPT]`.
//! - `claude`: supports `-p/--print` and `[prompt]` (with working directory set via `current_dir`).
//! - `pi`: minimal non-interactive fallback (`pi -p <prompt>`).
//!
//! Regardless of CLI exit status, the orchestrator always runs independent out-of-scope disk hash
//! checks, scripted acceptance gates, and independent reviewer verification.

use std::{
    path::Path,
    process::Stdio,
    time::Duration,
};

use anyhow::{Result, bail};
use tokio_util::sync::CancellationToken;

use crate::{
    crew::{
        bot::{BotExecutorKind, BotRunContext, BotRunReport},
        exec::truncate_head_tail,
    },
    llm::AgentMode,
    process::{ProcessTree, command},
};

/// Build `(program, args)` for an external CLI bot invocation.
///
/// Pure function for unit-testing argv construction without spawning processes.
pub fn build_cli_argv(
    executor: BotExecutorKind,
    workspace: &Path,
    prompt: &str,
    model_override: Option<&str>,
    write_allowed: bool,
) -> Result<(String, Vec<String>)> {
    match executor {
        BotExecutorKind::Native => {
            bail!("Native 执行器不通过外部 CLI 启动")
        }
        BotExecutorKind::CodexCli => {
            // Verified via `codex exec --help`: `-C/--cd`, `-s/--sandbox`, `-m/--model`, `[PROMPT]`.
            let mut args = vec![
                "exec".to_owned(),
                "--cd".to_owned(),
                workspace.display().to_string(),
                "--sandbox".to_owned(),
                if write_allowed {
                    "workspace-write".to_owned()
                } else {
                    "read-only".to_owned()
                },
            ];
            if let Some(model) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--model".to_owned());
                args.push(model.to_owned());
            }
            args.push(prompt.to_owned());
            Ok(("codex".to_owned(), args))
        }
        BotExecutorKind::ClaudeCli => {
            // Verified via `claude --help`: `-p` / `--print` for non-interactive output + `[prompt]`.
            let mut args = vec!["-p".to_owned()];
            if let Some(model) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--model".to_owned());
                args.push(model.to_owned());
            }
            args.push(prompt.to_owned());
            Ok(("claude".to_owned(), args))
        }
        BotExecutorKind::PiCli => {
            let mut args = vec!["-p".to_owned()];
            if let Some(model) = model_override.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--model".to_owned());
                args.push(model.to_owned());
            }
            args.push(prompt.to_owned());
            Ok(("pi".to_owned(), args))
        }
    }
}

/// Execute an external CLI worker with process-tree isolation, timeout, and cancellation.
pub async fn run_cli_worker(
    ctx: &BotRunContext,
    cancel: &CancellationToken,
) -> Result<BotRunReport> {
    let write_allowed = ctx.bot.permissions.write_files && ctx.mode == AgentMode::Drive;
    let combined_prompt = format!(
        "{}\n\n{}\n\n{}",
        ctx.bot.system_prompt, ctx.skill_bundle, ctx.initial_prompt
    );
    let (program, args) = build_cli_argv(
        ctx.bot.executor,
        &ctx.workspace,
        &combined_prompt,
        ctx.bot.model_override.as_deref(),
        write_allowed,
    )?;

    let out_file = tempfile::NamedTempFile::new()?;
    let err_file = tempfile::NamedTempFile::new()?;
    let out_stdio = out_file.reopen()?;
    let err_stdio = err_file.reopen()?;

    let mut cmd = command(&program);
    cmd.args(&args)
        .current_dir(&ctx.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_stdio))
        .stderr(Stdio::from(err_stdio));

    let mut tree = ProcessTree::spawn(&mut cmd)
        .map_err(|e| anyhow::anyhow!("启动外部 CLI `{program}` 失败：{e}"))?;

    let timeout_dur = Duration::from_secs(ctx.command_timeout_secs.max(1));
    let mut timed_out = false;
    let mut stopped = false;
    let mut exit_code = None;

    tokio::select! {
        res = tokio::time::timeout(timeout_dur, tree.wait()) => {
            match res {
                Ok(Ok(status)) => exit_code = status.code(),
                Ok(Err(e)) => {
                    tree.terminate(Duration::from_millis(500)).await;
                    bail!("等待外部 CLI `{program}` 失败：{e}");
                }
                Err(_) => {
                    timed_out = true;
                    tree.terminate(Duration::from_millis(500)).await;
                }
            }
        }
        _ = cancel.cancelled() => {
            stopped = true;
            tree.terminate(Duration::from_millis(500)).await;
        }
    }
    drop(tree);

    let stdout = truncate_head_tail(&std::fs::read(out_file.path()).unwrap_or_default());
    let stderr = truncate_head_tail(&std::fs::read(err_file.path()).unwrap_or_default());

    if stopped {
        return Ok(BotRunReport {
            summary: format!("外部 CLI `{program}` 已被用户停止"),
            stopped: true,
            ..Default::default()
        });
    }
    if timed_out {
        bail!("外部 CLI `{program}` 执行超时（{}s）", ctx.command_timeout_secs);
    }
    if exit_code != Some(0) {
        bail!(
            "外部 CLI `{program}` 返回非零退出码 {exit_code:?}：{}",
            stderr.chars().take(400).collect::<String>()
        );
    }

    let summary = if stdout.trim().is_empty() {
        format!("外部 CLI `{program}` 已退出（exit 0）")
    } else {
        stdout.trim().chars().take(2000).collect()
    };

    Ok(BotRunReport {
        summary,
        restatement: None,
        files_changed: Vec::new(),
        open_issues: Vec::new(),
        llm_calls: 1,
        stopped: false,
        budget_exhausted: false,
    })
}
