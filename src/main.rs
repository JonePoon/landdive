use anyhow::Result;
use clap::Parser;
use landdive::{
    auth,
    backend::Backend,
    brand,
    options::{Mode, Options, Transport},
    protocol::{self, Trace},
};
#[allow(unused_imports)]
use landdive::{eprint, eprintln, print, println};
use std::{ffi::OsString, io::IsTerminal, process::ExitCode};

async fn run_async(opts: Options) -> Result<()> {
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
    let normalized_args = normalize_mcp_subcommand(raw_os_args);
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
