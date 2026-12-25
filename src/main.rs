use anyhow::Result;
use clap::Parser;
use landdive::{
    auth,
    backend::Backend,
    brand,
    crew::{
        ControlDirective, CrewConfig, CrewOrchestrator, CrewRunState, CrewStartRequest, CrewStatus,
        SkillLibrary, TaskStatus, Verdict, default_bot_roster, parse_control_directive,
    },
    options::{Mode, Options, Transport},
    protocol::{self, Trace},
};
#[allow(unused_imports)]
use landdive::{eprint, eprintln, print, println};
use std::{
    ffi::OsString,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, BufReader};

async fn run_async(opts: Options) -> Result<()> {
    if opts.crew || opts.crew_skills {
        return run_crew_cli(opts).await;
    }
    if opts.mcp {
        return landdive::mcp::run(opts).await;
    }
    if opts.login {
        return auth::login_for(&opts.accounts).await;
    }
    if opts.check_update {
        return landdive::update::run_cli_check_update().await;
    }
    if opts.update {
        return landdive::update::run_cli_update().await;
    }
    if opts.install_gnome_extension {
        return landdive::gnome_overlay::install_extension().await;
    }
    if opts.probe {
        protocol::probe_with_options(&opts).await?;
        let stats = landdive::task_memory::memory_stats();
        let status = if opts.task_memory_enabled() {
            "enabled"
        } else {
            "disabled"
        };
        println!(
            "Task memory: {status} ({} entries, {} bytes)",
            stats.entry_count, stats.bytes
        );
        return Ok(());
    }
    if opts.demo {
        return landdive::demo::run(&opts).await;
    }
    let interactive_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if opts.wake_word_enabled() {
        if !opts.uses_custom_llm() {
            auth::ensure_cli_auth(&opts.accounts, interactive_tty).await?;
        }
        return landdive::wake::run_headless(opts).await;
    }
    let trace = Trace::open(opts.trace.as_deref())?;
    let backend = Backend::open(&opts).await?;
    match opts.transport() {
        Transport::Rust => landdive::native::run(&opts, backend, trace).await,
        Transport::Chrome => {
            if !opts.uses_custom_llm() && interactive_tty {
                auth::ensure_cli_auth(&opts.accounts, true).await?;
            }
            landdive::browser::run(opts, backend, trace).await
        }
    }
}

fn run(mut opts: Options) -> Result<()> {
    #[cfg(target_os = "linux")]
    if opts.list_displays {
        return landdive::backend::list_x11_displays();
    }
    #[cfg(windows)]
    if opts.list_displays {
        return landdive::backend::list_windows_displays();
    }
    if opts.reset_task_memory {
        if landdive::task_memory::reset_memory()? {
            println!("Cross-session task memory cleared.");
        } else {
            println!("No cross-session task memory records found.");
        }
        return Ok(());
    }
    opts.load_session_config()?;
    opts.validate()?;
    if !(opts.demo
        || opts.mcp
        || opts.crew
        || opts.crew_skills
        || opts.print_context
        || opts.install_gnome_extension
        || opts.check_update
        || opts.update)
    {
        opts.accounts = auth::Accounts::load(opts.account.as_deref(), opts.login)?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?;
    if opts.print_context {
        let backend = runtime.block_on(Backend::open(&opts))?;
        let session = runtime.block_on(backend.screen.prepare_session(&opts, &backend.capture))?;
        println!("{}", session["context"].as_str().unwrap_or_default());
        Ok(())
    } else if opts.bar {
        landdive::bar::run(opts, runtime.handle().clone())
    } else {
        runtime.block_on(run_async(opts))
    }
}

fn main() -> ExitCode {
    #[cfg(windows)]
    enable_windows_dpi_awareness();

    let raw_os_args: Vec<OsString> = std::env::args_os().collect();
    let normalized_args = normalize_crew_subcommand(normalize_mcp_subcommand(raw_os_args));
    let (cli_args, start_minimized) = strip_minimized_flag(normalized_args);
    let is_mcp = is_mcp_invocation(&cli_args);

    #[cfg(windows)]
    let (desktop_launch, detached_console) = if is_mcp {
        (false, false)
    } else {
        windows_launch_console(start_minimized)
    };
    #[cfg(not(windows))]
    let (desktop_launch, detached_console) = {
        let _ = is_mcp;
        (false, false)
    };

    let show_gui_error = desktop_launch || detached_console;
    install_panic_hook(show_gui_error);
    landdive::output::install_windows_exception_filter();
    landdive::output::append_runtime_log(
        "START",
        &format!(
            "app={} version={} desktop_launch={desktop_launch} minimized={start_minimized} args={}",
            brand::APP_NAME,
            env!("CARGO_PKG_VERSION"),
            std::env::args_os().len()
        ),
    );

    let mut opts = if desktop_launch {
        Options::parse_from(["landdive", "--mode", "windows", "--bar"])
    } else {
        Options::parse_from(&cli_args)
    };
    if opts.mirror_window {
        return match landdive::mirror::run_window() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("landdive: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    #[cfg(windows)]
    if !desktop_launch {
        let raw_args: Vec<String> = cli_args
            .iter()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if should_default_to_windows_mode(&raw_args, &opts) {
            opts.mode = Mode::Windows;
        }
    }
    if opts.bar {
        landdive::output::enable_bar_mode();
    }
    match run(opts) {
        Ok(()) => {
            landdive::output::append_runtime_log("EXIT", "clean exit (ExitCode::SUCCESS)");
            ExitCode::SUCCESS
        }
        Err(e) => {
            let report = format!("{} fatal error:\n{e:#}\n", brand::APP_NAME);
            let _ = landdive::output::write_crash_report(&report);
            #[cfg(windows)]
            if show_gui_error {
                show_windows_startup_error(&e);
            }
            eprintln!("landdive: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Support both `landdive mcp ...` subcommand style and `landdive --mcp ...` flag style.
fn normalize_mcp_subcommand(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.get(1).is_some_and(|arg| arg == "mcp") {
        args[1] = OsString::from("--mcp");
    }
    args
}

/// Support `landdive crew`, `landdive crew skills`, and `landdive crew run <目标...>` subcommands.
fn normalize_crew_subcommand(args: Vec<OsString>) -> Vec<OsString> {
    if !args.get(1).is_some_and(|arg| arg == "crew") {
        return args;
    }
    if args.get(2).is_some_and(|arg| arg == "skills") {
        let mut out = vec![
            args[0].clone(),
            OsString::from("--crew"),
            OsString::from("--crew-skills"),
        ];
        out.extend(args.iter().skip(3).cloned());
        return out;
    }
    if args.get(2).is_some_and(|arg| arg == "run") {
        return normalize_crew_run_args(&args);
    }
    let mut out = args;
    out[1] = OsString::from("--crew");
    out
}

/// Pure argument splitter for `landdive crew run <goal words...> [--flags...]` (index 2 == "run").
fn normalize_crew_run_args(args: &[OsString]) -> Vec<OsString> {
    let mut out = vec![args[0].clone(), OsString::from("--crew")];
    let mut goal_words: Vec<String> = Vec::new();
    let mut flags: Vec<OsString> = Vec::new();
    let mut seen_flag = false;
    for tok in args.iter().skip(3) {
        if !seen_flag && tok.to_string_lossy().starts_with('-') {
            seen_flag = true;
        }
        if seen_flag {
            flags.push(tok.clone());
        } else {
            goal_words.push(tok.to_string_lossy().into_owned());
        }
    }
    if !goal_words.is_empty() {
        out.push(OsString::from("--crew-goal"));
        out.push(OsString::from(goal_words.join(" ")));
    }
    out.extend(flags);
    out
}

fn truncate_crew_text(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() > max_chars {
        let mut s: String = single_line.chars().take(max_chars).collect();
        s.push('…');
        s
    } else {
        single_line
    }
}

fn crew_skill_source_label(dir: Option<&Path>) -> String {
    dir.map(|p| {
        p.parent()
            .map(|parent| parent.display().to_string())
            .unwrap_or_else(|| p.display().to_string())
    })
    .unwrap_or_else(|| "内置技能".to_owned())
}

fn crew_state_label_zh(state: CrewRunState) -> &'static str {
    match state {
        CrewRunState::Idle => "空闲",
        CrewRunState::Running => "运行中",
        CrewRunState::Paused => "已暂停",
        CrewRunState::Completed => "已完成",
        CrewRunState::CompletedWithIssues => "已完成（有待补验/问题项）",
        CrewRunState::Stopped => "已停止",
    }
}

fn print_crew_final_report(st: &CrewStatus) {
    println!("\n========== 工程 Crew 本轮总结 ==========");
    println!(
        "整体状态：{}（LLM 调用 {} 次，目标：{}）",
        crew_state_label_zh(st.state),
        st.llm_calls,
        truncate_crew_text(&st.goal, 100)
    );
    for t in &st.tasks {
        println!(
            "  - [{}] {} | 状态：{} | 负责人：{} | 尝试 {} 次",
            t.id,
            t.title,
            t.status.label_zh(),
            t.owner,
            t.attempt
        );
        for v in &t.verdicts {
            println!(
                "      验收「{}」：{}（退出码 {:?}，通过测试 {:?}）{}",
                v.name,
                v.verdict.label_zh(),
                v.exit_code,
                v.passed_tests,
                if v.reason.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", truncate_crew_text(&v.reason, 120))
                }
            );
        }
        let needs_followup = t.status == TaskStatus::Unverified
            || t.status == TaskStatus::Blocked
            || matches!(t.last_verdict, Some(Verdict::NotVerified | Verdict::Blocked));
        if needs_followup {
            let reason = t
                .notes
                .last()
                .cloned()
                .or_else(|| t.verdicts.last().map(|v| v.reason.clone()))
                .unwrap_or_else(|| "缺少有效验收通过证据（NotVerified/待补验 不算通过）".to_owned());
            println!("      ↳ 待补验/阻塞原因：{}", truncate_crew_text(&reason, 160));
        }
    }
    println!("输入新目标可继续派活，输入 /quit 退出");
}

fn write_crew_last_status(st: &CrewStatus) {
    let Some(base) = landdive::config::default_state_dir() else {
        return;
    };
    let dir = base.join("crew");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let tmp = dir.join("last_status.json.tmp");
    let dst = dir.join("last_status.json");
    if std::fs::write(&tmp, serde_json::to_string_pretty(st).unwrap_or_default()).is_ok() {
        if dst.exists() {
            let _ = std::fs::remove_file(&dst);
        }
        let _ = std::fs::rename(&tmp, &dst);
    }
}

fn is_crew_terminal(state: CrewRunState) -> bool {
    matches!(
        state,
        CrewRunState::Completed | CrewRunState::CompletedWithIssues | CrewRunState::Stopped
    )
}

fn is_quit_command(line: &str) -> bool {
    matches!(line.trim(), "/quit" | "/exit" | "退出程序")
}

async fn run_crew_cli(opts: Options) -> Result<()> {
    let workspace = opts
        .crew_workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let extra_dirs = landdive::mcp::merge_crew_skill_dirs(opts.crew_skill_dir.clone());

    if opts.crew_skills {
        let lib = SkillLibrary::discover(&workspace, &extra_dirs, true);
        let skills = lib.list();
        let builtin_count = skills.iter().filter(|s| s.builtin).count();
        println!("工程 Crew 技能库（工作区：{}）", workspace.display());
        println!(
            "共 {} 项技能：内置 {} 项，外部目录加载 {} 项。",
            skills.len(),
            builtin_count,
            skills.len() - builtin_count
        );
        for dir in &extra_dirs {
            let hits = skills
                .iter()
                .filter(|s| s.dir.as_deref().is_some_and(|d| d.starts_with(dir)))
                .count();
            println!("  目录 {}：命中 {} 项", dir.display(), hits);
        }
        println!("\nID | 名称 | 来源 | 简介");
        println!("---|---|---|---");
        for s in &skills {
            println!(
                "{} | {} | {} | {}",
                s.id,
                s.name,
                crew_skill_source_label(s.dir.as_deref()),
                truncate_crew_text(&s.description, 80)
            );
        }
        return Ok(());
    }

    let base_llm = opts.llm_config();
    let crew_cfg = CrewConfig {
        workspace: workspace.clone(),
        extra_skill_dirs: extra_dirs,
        mode: base_llm.agent_mode,
        ..Default::default()
    };
    let orch = CrewOrchestrator::new(base_llm.clone(), crew_cfg)?;
    if let Ok(mut slot) = landdive::crew::global_slot().lock() {
        *slot = Some(orch.clone());
    }
    let mut events_rx = orch.subscribe();

    let roster = default_bot_roster();
    let skill_count = orch.list_skills().len();
    println!("========================================");
    println!("  Landdive 多机器人工程 Crew 实时控制台");
    println!("========================================");
    println!(
        "模型：provider={:?} ({}) | model={} | base_url={} | 模式={}",
        base_llm.provider,
        base_llm.provider.label(),
        base_llm.model,
        base_llm.base_url,
        base_llm.agent_mode.short_label()
    );
    println!("工作区：{}", workspace.display());
    println!(
        "机器人阵容（6）：{}",
        roster
            .iter()
            .map(|b| format!("{}({})", b.name, b.id))
            .collect::<Vec<_>>()
            .join("、")
    );
    println!("已发现工程技能：{} 项（离线加载，不发送密钥）", skill_count);
    println!(
        "实时控制：输入任意文字=实时转向纠偏；@开发/@审查/@验收/@治理/@规划=指定机器人；\n\
         暂停/继续/停止/进度 或 /pause /resume /stop /status=立即控制；/quit=退出"
    );

    let mut stdin_lines = BufReader::new(tokio::io::stdin()).lines();
    let mut goal = opts
        .crew_goal
        .clone()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if opts.has_explicit_prompt() {
                Some(opts.prompt().trim().to_owned())
            } else {
                None
            }
        });

    while goal.is_none() {
        use std::io::Write as _;
        print!("\n请输入第一个工程目标（输入 /quit 退出）：");
        let _ = std::io::stdout().flush();
        tokio::select! {
            res = stdin_lines.next_line() => {
                match res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if is_quit_command(trimmed) {
                            println!("[crew] 用户退出，未启动任务。");
                            return Ok(());
                        }
                        goal = Some(trimmed.to_owned());
                    }
                    Ok(None) => {
                        println!("\n[crew] stdin EOF，未启动任务，正常退出。");
                        return Ok(());
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            _ = tokio::signal::ctrl_c() => {
                println!("\n[crew] 收到 Ctrl+C，退出。");
                return Ok(());
            }
        }
    }

    let initial_goal = goal.unwrap_or_default();
    orch.start(CrewStartRequest {
        goal: initial_goal,
        tasks: Vec::new(),
    })
    .map_err(|e| anyhow::anyhow!("启动工程 Crew 失败：{e}"))?;

    let mut reported_terminal = false;
    let mut events_closed = false;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_tool_print: Option<Instant> = None;

    loop {
        tokio::select! {
            line_res = stdin_lines.next_line() => {
                match line_res {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if is_quit_command(trimmed) {
                            orch.stop();
                            println!("[crew] 收到退出命令，已停止所有工程任务并退出。");
                            break;
                        }
                        let state = orch.status().state;
                        let directive = parse_control_directive(trimmed, &roster);
                        let pure_control = matches!(
                            directive,
                            ControlDirective::Pause
                                | ControlDirective::Resume
                                | ControlDirective::Stop
                                | ControlDirective::Status
                        );
                        if is_crew_terminal(state) && !pure_control {
                            match orch.start(CrewStartRequest {
                                goal: trimmed.to_owned(),
                                tasks: Vec::new(),
                            }) {
                                Ok(()) => {
                                    reported_terminal = false;
                                    println!("[crew] 已启动新一轮工程任务：{trimmed}");
                                }
                                Err(e) => println!("[crew] 启动新任务失败：{e}"),
                            }
                        } else if let Err(e) = orch.steer(trimmed) {
                            println!("[crew] 指令执行失败：{e}");
                        } else {
                            println!("[crew] 已投递实时指令：{}", truncate_crew_text(trimmed, 80));
                        }
                    }
                    Ok(None) => {
                        orch.stop();
                        println!("\n[crew] stdin EOF，已停止工程任务并正常退出。");
                        break;
                    }
                    Err(e) => {
                        orch.stop();
                        return Err(e.into());
                    }
                }
            }
            ev = events_rx.recv(), if !events_closed => {
                match ev {
                    Ok(ev) => {
                        if ev.kind == "tool" {
                            let now = Instant::now();
                            let throttled = last_tool_print
                                .is_some_and(|t| now.duration_since(t) < Duration::from_secs(2));
                            if throttled {
                                continue;
                            }
                            last_tool_print = Some(now);
                        }
                        let scope = match (&ev.task_id, &ev.bot_id) {
                            (Some(t), Some(b)) => format!("[{t}@{b}]"),
                            (Some(t), None) => format!("[{t}]"),
                            (None, Some(b)) => format!("[@{b}]"),
                            (None, None) => String::new(),
                        };
                        println!("[{}] {} {}", ev.kind, scope, truncate_crew_text(&ev.message, 220));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        println!("[crew] 事件消费滞后，已跳过 {n} 条历史事件");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        events_closed = true;
                    }
                }
            }
            _ = tick.tick() => {
                let st = orch.status();
                if is_crew_terminal(st.state) && !reported_terminal {
                    print_crew_final_report(&st);
                    reported_terminal = true;
                } else if !is_crew_terminal(st.state) {
                    reported_terminal = false;
                }
                write_crew_last_status(&st);
            }
            _ = tokio::signal::ctrl_c() => {
                orch.stop();
                println!("\n[crew] 收到 Ctrl+C，已停止工程任务并退出。");
                break;
            }
        }
    }

    Ok(())
}

/// Returns `true` when normalized CLI arguments launch the MCP stdio server.
fn is_mcp_invocation(args: &[OsString]) -> bool {
    let mut expect_value = false;
    for arg in args.iter().skip(1) {
        let s = arg.to_string_lossy();
        if s == "--" {
            break;
        }
        if expect_value {
            expect_value = false;
            continue;
        }
        if s == "--mcp" {
            return true;
        }
        if matches!(
            s.as_ref(),
            "--prompt"
                | "--context"
                | "--system-prompt"
                | "--config"
                | "--session-config"
                | "--account"
                | "--mode"
                | "--ios-wda-url"
                | "--ios-mjpeg-url"
                | "--ios-view"
                | "--provider"
                | "--model"
                | "--base-url"
                | "--api-key"
                | "--trace"
                | "--planner-reasoning-effort"
                | "--planner-service-tier"
                | "--llm-reasoning-effort"
                | "--llm-service-tier"
        ) {
            expect_value = true;
        }
    }
    false
}

/// Strip standalone `--minimized` startup flags (commonly passed by Windows autostart entries)
/// before invoking `clap`, and default bare `--minimized` launches into `--bar` mode.
fn strip_minimized_flag(args: Vec<OsString>) -> (Vec<OsString>, bool) {
    let mut filtered = Vec::with_capacity(args.len() + 1);
    let mut minimized = false;
    let mut after_double_dash = false;
    let mut expect_value = false;

    for (idx, arg) in args.into_iter().enumerate() {
        if idx == 0 {
            filtered.push(arg);
            continue;
        }
        if after_double_dash {
            filtered.push(arg);
            continue;
        }
        if expect_value {
            expect_value = false;
            filtered.push(arg);
            continue;
        }
        let s = arg.to_string_lossy();
        if s == "--" {
            after_double_dash = true;
            filtered.push(arg);
            continue;
        }
        if s == "--minimized" {
            minimized = true;
            continue;
        }
        if matches!(
            s.as_ref(),
            "--prompt"
                | "--context"
                | "--system-prompt"
                | "--config"
                | "--session-config"
                | "--account"
                | "--mode"
                | "--ios-wda-url"
                | "--ios-mjpeg-url"
                | "--ios-view"
                | "--provider"
                | "--model"
                | "--base-url"
                | "--api-key"
                | "--trace"
                | "--planner-reasoning-effort"
                | "--planner-service-tier"
                | "--llm-reasoning-effort"
                | "--llm-service-tier"
        ) {
            expect_value = true;
        }
        filtered.push(arg);
    }

    if minimized {
        let has_explicit_command = filtered.iter().skip(1).any(|a| {
            let s = a.to_string_lossy();
            matches!(
                s.as_ref(),
                "--bar"
                    | "--mcp"
                    | "--probe"
                    | "--doctor"
                    | "--login"
                    | "--demo"
                    | "--check-update"
                    | "--update"
                    | "--install-gnome-extension"
                    | "--print-context"
                    | "--list-displays"
                    | "--reset-task-memory"
                    | "--mirror-window"
                    | "--help"
                    | "-h"
                    | "--version"
                    | "-V"
            )
        });
        if !has_explicit_command {
            filtered.push(OsString::from("--bar"));
        }
    }

    (filtered, minimized)
}

#[cfg(any(windows, test))]
fn is_desktop_launch(arg_count: usize, console_processes: u32) -> bool {
    // Explorer starts a console executable with its own console. An existing
    // shell shares its console with the child. Zero means the query failed.
    arg_count == 1 && console_processes == 1
}

#[cfg(any(windows, test))]
fn should_detach_private_console(
    desktop_launch: bool,
    minimized: bool,
    console_processes: u32,
) -> bool {
    desktop_launch || (minimized && console_processes == 1)
}

#[cfg(any(windows, test))]
fn should_default_to_windows_mode(raw_args: &[String], opts: &Options) -> bool {
    let explicit_mode = raw_args
        .iter()
        .any(|arg| arg == "--mode" || arg.starts_with("--mode="));
    !explicit_mode
        && opts.mode == Mode::Sandbox
        && !opts.probe
        && !opts.login
        && !opts.demo
        && !opts.install_gnome_extension
        && !opts.reset_task_memory
        && !opts.mirror_window
        && !opts.crew
        && !opts.crew_skills
        && (opts.bar || opts.interactive || opts.mcp || opts.has_explicit_prompt())
}

#[cfg(windows)]
fn windows_launch_console(minimized: bool) -> (bool, bool) {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};

    let mut attached = [0; 2];
    let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), 2) };
    let desktop_launch = is_desktop_launch(std::env::args_os().len(), count);
    let detach = should_detach_private_console(desktop_launch, minimized, count);
    if detach {
        unsafe { FreeConsole() };
        landdive::output::detach_console_streams();
    }
    (desktop_launch, detach)
}

fn install_panic_hook(desktop_launch: bool) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_owned());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_owned()
        };
        let bt = std::backtrace::Backtrace::force_capture();
        let report = format!("Landdive panic at {loc}: {payload}\n\n{bt}\n");
        let log_path = landdive::output::write_crash_report(&report);
        if desktop_launch {
            #[cfg(windows)]
            {
                let path_hint = log_path
                    .as_ref()
                    .map(|p| format!("\n\n崩溃日志已保存至：\n{}", p.display()))
                    .unwrap_or_default();
                let err = anyhow::anyhow!("程序发生未捕获异常 ({loc})：\n{payload}{path_hint}");
                show_windows_startup_error(&err);
            }
        } else {
            previous(info);
        }
    }));
}

#[test]
fn only_an_argument_free_private_console_opens_the_bar() {
    assert!(is_desktop_launch(1, 1));
    assert!(!is_desktop_launch(1, 0));
    assert!(!is_desktop_launch(1, 2));
    assert!(!is_desktop_launch(2, 1));
}

#[test]
fn windows_cli_defaults_to_windows_mode_only_without_explicit_mode_flag() {
    let bar = Options::parse_from(["landdive", "--bar"]);
    assert!(should_default_to_windows_mode(&["--bar".into()], &bar));

    let prompted = Options::parse_from(["landdive", "--prompt", "open notepad"]);
    assert!(should_default_to_windows_mode(
        &["--prompt".into(), "open notepad".into()],
        &prompted
    ));

    let explicit_sandbox =
        Options::parse_from(["landdive", "--mode", "sandbox", "--prompt", "click"]);
    assert!(!should_default_to_windows_mode(
        &[
            "--mode".into(),
            "sandbox".into(),
            "--prompt".into(),
            "click".into(),
        ],
        &explicit_sandbox
    ));

    let plain = Options::parse_from(["landdive"]);
    assert!(!should_default_to_windows_mode(&[], &plain));

    let mcp = Options::parse_from(["landdive", "--mcp"]);
    assert!(should_default_to_windows_mode(&["--mcp".into()], &mcp));

    let mcp_sandbox = Options::parse_from(["landdive", "--mcp", "--mode", "sandbox"]);
    assert!(!should_default_to_windows_mode(
        &["--mcp".into(), "--mode".into(), "sandbox".into()],
        &mcp_sandbox
    ));
}

#[test]
fn crew_subcommand_normalizes_variants_and_preserves_flags() {
    // 1. Bare `landdive crew` -> `--crew`
    let bare = normalize_crew_subcommand(vec!["landdive".into(), "crew".into()]);
    let opts = Options::parse_from(&bare);
    assert!(opts.crew && !opts.crew_skills && opts.crew_goal.is_none());

    // 2. `landdive crew skills` -> `--crew --crew-skills`
    let skills = normalize_crew_subcommand(vec![
        "landdive".into(),
        "crew".into(),
        "skills".into(),
    ]);
    let opts = Options::parse_from(&skills);
    assert!(opts.crew && opts.crew_skills);

    // 3. `landdive crew run 修bug` -> `--crew --crew-goal "修bug"`
    let run = normalize_crew_subcommand(vec![
        "landdive".into(),
        "crew".into(),
        "run".into(),
        "修bug".into(),
    ]);
    let opts = Options::parse_from(&run);
    assert!(opts.crew && !opts.crew_skills);
    assert_eq!(opts.crew_goal.as_deref(), Some("修bug"));

    // 4. Multi-word goal + trailing flags preserved verbatim for clap
    let run_flags = normalize_crew_subcommand(vec![
        "landdive".into(),
        "crew".into(),
        "run".into(),
        "修一下".into(),
        "测试".into(),
        "--crew-workspace".into(),
        "D:/proj".into(),
        "--crew-skill-dir".into(),
        "D:/skills".into(),
    ]);
    let opts = Options::parse_from(&run_flags);
    assert!(opts.crew);
    assert_eq!(opts.crew_goal.as_deref(), Some("修一下 测试"));
    assert_eq!(opts.crew_workspace.as_deref(), Some(Path::new("D:/proj")));
    assert_eq!(opts.crew_skill_dir, vec![PathBuf::from("D:/skills")]);

    // 5. Non-crew invocations (including --prompt "crew") untouched
    let prompt_mcp = normalize_crew_subcommand(vec![
        "landdive".into(),
        "--prompt".into(),
        "crew".into(),
    ]);
    assert_eq!(
        prompt_mcp,
        vec!["landdive", "--prompt", "crew"]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
    );
    assert!(!Options::parse_from(&prompt_mcp).crew);

    // 6. `crew` composes cleanly with mcp normalizer and conflicts with --bar/--mcp
    let chained = normalize_crew_subcommand(normalize_mcp_subcommand(vec![
        "landdive".into(),
        "crew".into(),
        "--crew-skill-dir".into(),
        "/tmp/skills".into(),
    ]));
    assert!(chained.iter().any(|a| a == "--crew"));
    assert!(
        Options::try_parse_from(["landdive", "--crew", "--bar"]).is_err(),
        "crew must conflict with bar"
    );
    assert!(
        Options::try_parse_from(["landdive", "--crew", "--mcp"]).is_err(),
        "crew must conflict with mcp"
    );
}

#[test]
fn mcp_subcommand_alias_normalizes_cleanly_without_touching_flag_values() {
    let args = normalize_mcp_subcommand(vec![
        OsString::from("landdive"),
        OsString::from("mcp"),
        OsString::from("--monitors"),
        OsString::from("primary"),
    ]);
    assert!(is_mcp_invocation(&args));
    let opts = Options::parse_from(&args);
    assert!(opts.mcp);

    let untouched = normalize_mcp_subcommand(vec![
        OsString::from("landdive"),
        OsString::from("--prompt"),
        OsString::from("mcp"),
    ]);
    assert!(!is_mcp_invocation(&untouched));
    let opts2 = Options::parse_from(&untouched);
    assert!(!opts2.mcp);
    assert_eq!(opts2.prompt(), "mcp");
}

#[test]
fn minimized_flag_is_accepted_and_defaults_to_bar_mode() {
    let (args, minimized) = strip_minimized_flag(vec![
        OsString::from("landdive"),
        OsString::from("--minimized"),
    ]);
    assert!(minimized);
    let opts = Options::parse_from(&args);
    assert!(opts.bar);
    assert!(should_detach_private_console(false, minimized, 1));
    assert!(!should_detach_private_console(false, minimized, 2));

    let (args2, minimized2) = strip_minimized_flag(vec![
        OsString::from("landdive"),
        OsString::from("--bar"),
        OsString::from("--minimized"),
    ]);
    assert!(minimized2);
    let opts2 = Options::parse_from(&args2);
    assert!(opts2.bar);

    // `--minimized` passed as the value of `--prompt` must not be stripped as a flag.
    let (args3, minimized3) = strip_minimized_flag(vec![
        OsString::from("landdive"),
        OsString::from("--prompt"),
        OsString::from("--minimized"),
    ]);
    assert!(!minimized3);
    assert_eq!(
        args3,
        vec![
            OsString::from("landdive"),
            OsString::from("--prompt"),
            OsString::from("--minimized"),
        ]
    );

    let (args4, minimized4) = strip_minimized_flag(vec![
        OsString::from("landdive"),
        OsString::from("--prompt=--minimized"),
    ]);
    assert!(!minimized4);
    let opts4 = Options::parse_from(&args4);
    assert!(!opts4.bar);

    let (args5, minimized5) = strip_minimized_flag(vec![
        OsString::from("landdive"),
        OsString::from("--reset-task-memory"),
        OsString::from("--minimized"),
    ]);
    assert!(minimized5);
    let opts5 = Options::parse_from(&args5);
    assert!(opts5.reset_task_memory);
    assert!(!opts5.bar);
    assert!(!should_default_to_windows_mode(
        &["--reset-task-memory".into()],
        &opts5
    ));
}

#[cfg(windows)]
fn show_windows_startup_error(error: &anyhow::Error) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};

    let title: Vec<_> = format!("{} ({})", brand::APP_NAME, brand::SHORT_NAME)
        .encode_utf16()
        .chain([0])
        .collect();
    let message: Vec<_> = format!("{error:#}").encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            message.as_ptr(),
            title.as_ptr(),
            MB_ICONERROR,
        );
    }
}

#[cfg(windows)]
fn enable_windows_dpi_awareness() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // Ensure xcap, enigo (GetSystemMetrics), and the Win32 layered overlay all
    // share physical pixel coordinates on scaled displays.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
