//! Broken-pipe-tolerant standard output handling for `--bar` mode.
//!
//! When `--bar` is launched by a wrapper or desktop session whose stdout/stderr
//! pipe closes while the bar is still alive, Rust's standard `println!` /
//! `eprintln!` macros panic on `BrokenPipe` (Unix `EPIPE`, Windows
//! `ERROR_BROKEN_PIPE = 109` / `ERROR_NO_DATA = 232`).
//!
//! In bar mode, this module suppresses broken-pipe write errors and redirects
//! the dead standard stream to `/dev/null` (Unix) or `\\.\NUL` (Windows) so
//! subsequent writes from third-party crates and child processes also stop
//! hitting the closed pipe. Outside bar mode, standard print behavior and
//! error handling are preserved unchanged.

use std::{
    fmt,
    io::{self, Write},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(any(windows, test))]
const WINDOWS_ERROR_INVALID_HANDLE: i32 = 6;
#[cfg(any(windows, test))]
const WINDOWS_ERROR_BROKEN_PIPE: i32 = 109;
#[cfg(any(windows, test))]
const WINDOWS_ERROR_NO_DATA: i32 = 232;

static BAR_OUTPUT: AtomicBool = AtomicBool::new(false);
static STDOUT_DETACHED: AtomicBool = AtomicBool::new(false);
static STDERR_DETACHED: AtomicBool = AtomicBool::new(false);

/// Standard output stream managed by this module.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    const fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

/// Enable broken-pipe suppression and null redirection for `--bar` mode.
pub fn enable_bar_mode() {
    BAR_OUTPUT.store(true, Ordering::Release);
}

/// Immediately redirect both stdout and stderr to `\\.\NUL` / `/dev/null` (used right after
/// `FreeConsole()` on Windows GUI double-click launches so stale console handles never cause
/// `ERROR_INVALID_HANDLE` panics on `println!`/`eprintln!`).
pub fn detach_console_streams() {
    detach_stream(Stream::Stdout);
    detach_stream(Stream::Stderr);
}

/// Returns whether `--bar` broken-pipe handling is currently active.
pub fn is_bar_mode() -> bool {
    BAR_OUTPUT.load(Ordering::Acquire)
}

/// Returns whether stdout has been detached after encountering a broken pipe.
pub fn is_stdout_detached() -> bool {
    STDOUT_DETACHED.load(Ordering::Acquire)
}

/// Returns whether stderr has been detached after encountering a broken pipe.
pub fn is_stderr_detached() -> bool {
    STDERR_DETACHED.load(Ordering::Acquire)
}

#[cfg(any(windows, test))]
const fn is_windows_broken_pipe_code(code: i32) -> bool {
    matches!(
        code,
        WINDOWS_ERROR_INVALID_HANDLE | WINDOWS_ERROR_BROKEN_PIPE | WINDOWS_ERROR_NO_DATA
    )
}

/// Returns whether `err` represents a closed output pipe.
pub fn is_broken_pipe(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        err.kind() == io::ErrorKind::BrokenPipe
            || err.raw_os_error().is_some_and(is_windows_broken_pipe_code)
    }
    #[cfg(not(windows))]
    {
        err.kind() == io::ErrorKind::BrokenPipe
    }
}

fn detached_flag(stream: Stream) -> &'static AtomicBool {
    match stream {
        Stream::Stdout => &STDOUT_DETACHED,
        Stream::Stderr => &STDERR_DETACHED,
    }
}

fn detach_stream(stream: Stream) {
    if !detached_flag(stream).swap(true, Ordering::AcqRel) {
        let _ = redirect_stream_to_null(stream);
    }
}

fn write_stream_args<W: Write>(
    writer: &mut W,
    args: fmt::Arguments<'_>,
    newline: bool,
) -> io::Result<()> {
    if newline {
        writeln!(writer, "{args}")
    } else {
        writer.write_fmt(args)
    }
}

fn write_stream_newline<W: Write>(writer: &mut W) -> io::Result<()> {
    writeln!(writer)
}

fn finish_write<F>(result: io::Result<()>, bar_mode: bool, stream: Stream, on_broken_pipe: F)
where
    F: FnOnce(Stream),
{
    if let Err(err) = result {
        if bar_mode && is_broken_pipe(&err) {
            on_broken_pipe(stream);
            return;
        }
        panic!("failed printing to {}: {err}", stream.name());
    }
}

#[doc(hidden)]
pub fn write_stdout(args: fmt::Arguments<'_>) {
    let result = {
        let mut stdout = io::stdout().lock();
        write_stream_args(&mut stdout, args, false)
    };
    finish_write(result, is_bar_mode(), Stream::Stdout, detach_stream);
}

#[doc(hidden)]
pub fn write_stdout_line(args: fmt::Arguments<'_>) {
    let result = {
        let mut stdout = io::stdout().lock();
        write_stream_args(&mut stdout, args, true)
    };
    finish_write(result, is_bar_mode(), Stream::Stdout, detach_stream);
}

#[doc(hidden)]
pub fn write_stdout_newline() {
    let result = {
        let mut stdout = io::stdout().lock();
        write_stream_newline(&mut stdout)
    };
    finish_write(result, is_bar_mode(), Stream::Stdout, detach_stream);
}

#[doc(hidden)]
pub fn write_stderr(args: fmt::Arguments<'_>) {
    let result = {
        let mut stderr = io::stderr().lock();
        write_stream_args(&mut stderr, args, false)
    };
    finish_write(result, is_bar_mode(), Stream::Stderr, detach_stream);
}

#[doc(hidden)]
pub fn write_stderr_line(args: fmt::Arguments<'_>) {
    let result = {
        let mut stderr = io::stderr().lock();
        write_stream_args(&mut stderr, args, true)
    };
    finish_write(result, is_bar_mode(), Stream::Stderr, detach_stream);
}

#[doc(hidden)]
pub fn write_stderr_newline() {
    let result = {
        let mut stderr = io::stderr().lock();
        write_stream_newline(&mut stderr)
    };
    finish_write(result, is_bar_mode(), Stream::Stderr, detach_stream);
}

fn should_use_null_child_stderr(
    bar_mode: bool,
    stderr_detached: bool,
    probe_broken: impl FnOnce() -> bool,
) -> bool {
    bar_mode && (stderr_detached || probe_broken())
}

/// Returns the stderr configuration to attach to spawned child processes.
///
/// Outside bar mode, children inherit stderr normally. In bar mode, if stderr
/// has already detached or probes as broken/missing, children receive
/// `Stdio::null()` so helpers like `freefall-rtc` do not inherit a dead pipe.
pub fn child_stderr() -> Stdio {
    if should_use_null_child_stderr(
        is_bar_mode(),
        is_stderr_detached(),
        probe_and_detach_broken_stderr,
    ) {
        Stdio::null()
    } else {
        Stdio::inherit()
    }
}

#[cfg(unix)]
fn open_null_file() -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).open("/dev/null")
}

#[cfg(unix)]
fn redirect_stream_to_null(stream: Stream) -> io::Result<()> {
    let null = open_null_file()?;
    match stream {
        Stream::Stdout => rustix::stdio::dup2_stdout(&null).map_err(io::Error::from),
        Stream::Stderr => rustix::stdio::dup2_stderr(&null).map_err(io::Error::from),
    }
}

#[cfg(unix)]
fn is_fd_broken_or_invalid(fd: rustix::fd::BorrowedFd<'_>) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut fds = [PollFd::new(&fd, PollFlags::empty())];
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match poll(&mut fds, Some(&zero)) {
        Ok(_) => {
            #[cfg(target_os = "linux")]
            let broken_flags = PollFlags::ERR | PollFlags::NVAL;
            #[cfg(not(target_os = "linux"))]
            let broken_flags = PollFlags::ERR;
            fds[0].revents().intersects(broken_flags)
        }
        Err(_) => false,
    }
}

#[cfg(unix)]
fn probe_and_detach_broken_stderr() -> bool {
    if is_fd_broken_or_invalid(rustix::stdio::stderr()) {
        detach_stream(Stream::Stderr);
        true
    } else {
        false
    }
}

#[cfg(windows)]
fn redirect_stream_to_null(stream: Stream) -> io::Result<()> {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle};
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
    };

    let null = std::fs::OpenOptions::new().write(true).open(r"\\.\NUL")?;
    let handle = null.into_raw_handle();
    let std_handle = match stream {
        Stream::Stdout => STD_OUTPUT_HANDLE,
        Stream::Stderr => STD_ERROR_HANDLE,
    };
    // SAFETY: `handle` is a newly opened OS file handle for `\\.\NUL`. We mark
    // it inheritable before installing it as the process standard handle so
    // child processes that inherit standard handles receive a valid null handle.
    // On failure we reconstruct `File` to avoid leaking the handle.
    unsafe {
        let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        if SetStdHandle(std_handle, handle) == 0 {
            let err = io::Error::last_os_error();
            drop(std::fs::File::from_raw_handle(handle));
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_windows_handle_broken_or_missing(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
    use windows_sys::Win32::{
        Foundation::{GetLastError, INVALID_HANDLE_VALUE, NO_ERROR},
        Storage::FileSystem::{FILE_TYPE_PIPE, FILE_TYPE_UNKNOWN, GetFileType, WriteFile},
    };

    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return true;
    }
    // SAFETY: `handle` is non-null and not `INVALID_HANDLE_VALUE`.
    match unsafe { GetFileType(handle) } {
        FILE_TYPE_UNKNOWN => unsafe { GetLastError() != NO_ERROR },
        FILE_TYPE_PIPE => {
            let mut written = 0u32;
            let empty: [u8; 0] = [];
            // SAFETY: A zero-byte `WriteFile` on a pipe handle checks whether
            // the read end has been closed without transmitting any data.
            let ok = unsafe {
                WriteFile(
                    handle,
                    empty.as_ptr(),
                    0,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let code = unsafe { GetLastError() } as i32;
                return is_windows_broken_pipe_code(code);
            }
            false
        }
        _ => false,
    }
}

#[cfg(windows)]
fn probe_and_detach_broken_stderr() -> bool {
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};

    // SAFETY: `GetStdHandle` is safe to call with `STD_ERROR_HANDLE`.
    let handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if is_windows_handle_broken_or_missing(handle) {
        detach_stream(Stream::Stderr);
        true
    } else {
        false
    }
}

#[cfg(not(any(unix, windows)))]
fn redirect_stream_to_null(_stream: Stream) -> io::Result<()> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn probe_and_detach_broken_stderr() -> bool {
    false
}

const MAX_RUNTIME_LOG_BYTES: u64 = 512 * 1024;

/// Scrub any known API key/token patterns before persisting log or crash text to disk.
pub fn sanitize_log_text(message: &str) -> String {
    crate::llm::config::redact_secret(message, None)
}

/// Return `%LOCALAPPDATA%\landdive\runtime.log` (or `$XDG_STATE_HOME/landdive/runtime.log`).
pub fn runtime_log_path() -> Option<std::path::PathBuf> {
    crate::config::default_state_dir().map(|d| d.join("runtime.log"))
}

/// Return `%LOCALAPPDATA%\landdive\crash.log` (or `$XDG_STATE_HOME/landdive/crash.log`).
pub fn crash_log_path() -> Option<std::path::PathBuf> {
    crate::config::default_state_dir().map(|d| d.join("crash.log"))
}

fn append_runtime_log_to(path: &std::path::Path, tag: &str, message: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let truncate = std::fs::metadata(path)
        .map(|m| m.len() >= MAX_RUNTIME_LOG_BYTES)
        .unwrap_or(false);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    let Ok(mut file) = opts.open(path) else {
        return;
    };
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let pid = std::process::id();
    let redacted = sanitize_log_text(message);
    let clean = redacted.replace(['\r', '\n'], " ");
    let _ = writeln!(
        file,
        "[{}.{:03} pid={pid} {tag}] {clean}",
        since_epoch.as_secs(),
        since_epoch.subsec_millis()
    );
}

/// Append one timestamped lifecycle/diagnostic line to `runtime.log` after secret redaction.
/// Never panics and truncates the file automatically if it grows beyond 512 KiB.
pub fn append_runtime_log(tag: &str, message: &str) {
    let Some(path) = runtime_log_path() else {
        return;
    };
    append_runtime_log_to(&path, tag, message);
}

fn write_crash_report_to(
    crash_path: &std::path::Path,
    runtime_path: Option<&std::path::Path>,
    report: &str,
) {
    if let Some(parent) = crash_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let redacted = sanitize_log_text(report);
    let _ = std::fs::write(crash_path, &redacted);
    let first_line = redacted.lines().next().unwrap_or("crash report written");
    if let Some(rt) = runtime_path {
        append_runtime_log_to(rt, "CRASH", first_line);
    }
}

/// Write a redacted crash report to `crash.log` and mirror a summary entry into `runtime.log`.
pub fn write_crash_report(report: &str) -> Option<std::path::PathBuf> {
    let path = crash_log_path()?;
    let runtime = runtime_log_path();
    write_crash_report_to(&path, runtime.as_deref(), report);
    Some(path)
}

/// Install a Windows `SetUnhandledExceptionFilter` callback so native Win32/COM/DXGI/OpenGL
/// exceptions (Access Violation, Stack Overflow, FastFail, etc.) that bypass Rust's panic hook
/// still persist a diagnostic record into `crash.log` and `runtime.log`.
#[cfg(windows)]
pub fn install_windows_exception_filter() {
    use windows_sys::Win32::System::{
        Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter},
        Threading::GetCurrentThreadId,
    };

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    unsafe extern "system" fn exception_filter(info: *const EXCEPTION_POINTERS) -> i32 {
        let (code, flags, addr) = if !info.is_null() {
            // SAFETY: Windows passes a valid `EXCEPTION_POINTERS` to the unhandled filter.
            let rec = unsafe { (*info).ExceptionRecord };
            if !rec.is_null() {
                unsafe {
                    (
                        (*rec).ExceptionCode as u32,
                        (*rec).ExceptionFlags,
                        (*rec).ExceptionAddress as usize,
                    )
                }
            } else {
                (0, 0, 0)
            }
        } else {
            (0, 0, 0)
        };
        let tid = unsafe { GetCurrentThreadId() };
        let pid = std::process::id();
        let report = format!(
            "Landdive native Windows exception: code=0x{code:08X} flags=0x{flags:08X} addr=0x{addr:016X} pid={pid} tid={tid}\n"
        );
        let _ = write_crash_report(&report);
        EXCEPTION_CONTINUE_SEARCH
    }

    // SAFETY: `exception_filter` has static lifetime and matches the Win32 ABI.
    unsafe {
        SetUnhandledExceptionFilter(Some(exception_filter));
    }
}

#[cfg(not(windows))]
pub fn install_windows_exception_filter() {}

/// Drop-in replacement for `std::print!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stdout(::std::format_args!($($arg)*));
        } else {
            ::std::print!($($arg)*);
        }
    }};
}

/// Drop-in replacement for `std::println!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! println {
    () => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stdout_newline();
        } else {
            ::std::println!();
        }
    }};
    ($($arg:tt)+) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stdout_line(::std::format_args!($($arg)+));
        } else {
            ::std::println!($($arg)+);
        }
    }};
}

/// Drop-in replacement for `std::eprint!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stderr(::std::format_args!($($arg)*));
        } else {
            ::std::eprint!($($arg)*);
        }
    }};
}

/// Drop-in replacement for `std::eprintln!` that suppresses broken pipes in bar mode.
#[macro_export]
macro_rules! eprintln {
    () => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stderr_newline();
        } else {
            ::std::eprintln!();
        }
    }};
    ($($arg:tt)+) => {{
        if $crate::output::is_bar_mode() {
            $crate::output::write_stderr_line(::std::format_args!($($arg)+));
        } else {
            ::std::eprintln!($($arg)+);
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct FailingWriter {
        error_factory: fn() -> io::Error,
    }

    impl FailingWriter {
        fn new(error_factory: fn() -> io::Error) -> Self {
            Self { error_factory }
        }
    }

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err((self.error_factory)())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn writes_formatted_inline_and_empty_lines() {
        let mut buf = Vec::new();
        write_stream_args(&mut buf, format_args!("hello {}", 42), true).unwrap();
        write_stream_newline(&mut buf).unwrap();
        write_stream_args(&mut buf, format_args!("inline"), false).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "hello 42\n\ninline");
    }

    #[test]
    fn broken_pipe_classification_matches_only_pipe_errors() {
        assert!(is_broken_pipe(&io::Error::new(
            io::ErrorKind::BrokenPipe,
            "pipe closed"
        )));
        assert!(!is_broken_pipe(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied"
        )));
        assert!(!is_broken_pipe(&io::Error::other("other")));

        assert!(is_windows_broken_pipe_code(WINDOWS_ERROR_BROKEN_PIPE));
        assert!(is_windows_broken_pipe_code(WINDOWS_ERROR_NO_DATA));
        assert!(!is_windows_broken_pipe_code(5));

        #[cfg(windows)]
        {
            assert!(is_broken_pipe(&io::Error::from_raw_os_error(
                WINDOWS_ERROR_BROKEN_PIPE
            )));
            assert!(is_broken_pipe(&io::Error::from_raw_os_error(
                WINDOWS_ERROR_NO_DATA
            )));
            assert!(!is_broken_pipe(&io::Error::from_raw_os_error(5)));
        }
    }

    #[test]
    fn bar_mode_suppresses_broken_pipe_and_detaches_stream() {
        let mut stdout_writer =
            FailingWriter::new(|| io::Error::new(io::ErrorKind::BrokenPipe, "closed stdout"));
        let mut detached_stdout = None;
        let res = write_stream_args(&mut stdout_writer, format_args!("msg"), true);
        finish_write(res, true, Stream::Stdout, |s| detached_stdout = Some(s));
        assert_eq!(detached_stdout, Some(Stream::Stdout));

        let mut stderr_writer =
            FailingWriter::new(|| io::Error::new(io::ErrorKind::BrokenPipe, "closed stderr"));
        let mut detached_stderr = None;
        let res = write_stream_newline(&mut stderr_writer);
        finish_write(res, true, Stream::Stderr, |s| detached_stderr = Some(s));
        assert_eq!(detached_stderr, Some(Stream::Stderr));

        #[cfg(windows)]
        {
            let mut win_writer =
                FailingWriter::new(|| io::Error::from_raw_os_error(WINDOWS_ERROR_NO_DATA));
            let mut detached = None;
            let res = write_stream_args(&mut win_writer, format_args!("win"), true);
            finish_write(res, true, Stream::Stdout, |s| detached = Some(s));
            assert_eq!(detached, Some(Stream::Stdout));

            let mut freed_console_writer =
                FailingWriter::new(|| io::Error::from_raw_os_error(WINDOWS_ERROR_INVALID_HANDLE));
            let mut detached_freed = None;
            let res = write_stream_args(&mut freed_console_writer, format_args!("freed"), true);
            finish_write(res, true, Stream::Stderr, |s| detached_freed = Some(s));
            assert_eq!(detached_freed, Some(Stream::Stderr));
        }
    }

    #[test]
    #[should_panic(expected = "failed printing to stderr")]
    fn bar_mode_still_panics_on_non_broken_pipe_error() {
        let mut writer =
            FailingWriter::new(|| io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        let res = write_stream_args(&mut writer, format_args!("msg"), true);
        finish_write(res, true, Stream::Stderr, |_| {
            panic!("should not detach on non-broken-pipe error")
        });
    }

    #[test]
    #[should_panic(expected = "failed printing to stdout")]
    fn non_bar_mode_panics_on_broken_pipe() {
        let mut writer = FailingWriter::new(|| io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
        let res = write_stream_args(&mut writer, format_args!("msg"), true);
        finish_write(res, false, Stream::Stdout, |_| {
            panic!("should not detach outside bar mode")
        });
    }

    #[test]
    fn real_closed_pipe_behavior_and_probe() {
        let (reader, mut writer) = io::pipe().unwrap();

        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            assert!(!is_fd_broken_or_invalid(writer.as_fd()));
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            assert!(!is_windows_handle_broken_or_missing(writer.as_raw_handle()));
        }

        drop(reader);

        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            assert!(is_fd_broken_or_invalid(writer.as_fd()));
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            assert!(is_windows_handle_broken_or_missing(writer.as_raw_handle()));
            assert!(is_windows_handle_broken_or_missing(std::ptr::null_mut()));
            assert!(is_windows_handle_broken_or_missing(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
            ));
        }

        // In bar mode, writing to the closed pipe is suppressed and triggers detach.
        let mut detached = None;
        let res = write_stream_args(&mut writer, format_args!("hello"), true);
        assert!(res.is_err());
        finish_write(res, true, Stream::Stdout, |s| detached = Some(s));
        assert_eq!(detached, Some(Stream::Stdout));

        // Outside bar mode, writing to the closed pipe still panics.
        let res = write_stream_newline(&mut writer);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            finish_write(res, false, Stream::Stdout, |_| {});
        }))
        .is_err();
        assert!(panicked);

        // On Unix, redirecting the dead pipe fd to /dev/null restores succeeding writes.
        #[cfg(unix)]
        {
            use std::os::fd::{AsFd, OwnedFd};
            let null = open_null_file().unwrap();
            let mut owned: OwnedFd = writer.into();
            rustix::io::dup2(&null, &mut owned).unwrap();
            let mut redirected: std::fs::File = owned.into();
            assert!(!is_fd_broken_or_invalid(redirected.as_fd()));
            write_stream_args(&mut redirected, format_args!("after redirect"), true).unwrap();
        }
    }

    #[test]
    fn child_stderr_policy_only_silences_broken_or_detached_bar_stderr() {
        assert!(!should_use_null_child_stderr(false, true, || {
            panic!("probe must not run outside bar mode")
        }));
        assert!(should_use_null_child_stderr(true, true, || {
            panic!("probe must not run once stderr is already detached")
        }));
        assert!(should_use_null_child_stderr(true, false, || true));
        assert!(!should_use_null_child_stderr(true, false, || false));
    }

    #[test]
    fn macros_handle_zero_arg_and_formatted_calls_without_import_pollution() {
        // `Write` is already imported in this module; macro invocations must
        // never inject a duplicate `use std::io::Write` or fail on 0-arg calls.
        let mut sink = Vec::new();
        writeln!(&mut sink, "check").unwrap();
        assert_eq!(sink, b"check\n");

        println!();
        println!("formatted {}", 1);
        print!("{}", "");
        eprintln!();
        eprintln!("formatted {}", 2);
        eprint!("{}", "");
    }

    #[test]
    fn runtime_log_and_crash_report_redact_leaked_secrets_before_disk_write() {
        let dir = tempfile::tempdir().unwrap();
        let runtime_path = dir.path().join("runtime.log");
        let crash_path = dir.path().join("crash.log");

        let leaked_runtime = format!(
            "Authorization: Bearer {tok} failed with {sk} and x-api-key: {xkey}",
            tok = "eyJhbGciOiJIUzI1NiJ9.supersecretpayload",
            sk = concat!("sk-", "proj1234567890abcdef"),
            xkey = "anthropic-secret-99887766",
        );
        append_runtime_log_to(&runtime_path, "ERR", &leaked_runtime);
        let runtime_text = std::fs::read_to_string(&runtime_path).unwrap();
        assert!(!runtime_text.contains("supersecretpayload"));
        assert!(!runtime_text.contains("proj1234567890abcdef"));
        assert!(!runtime_text.contains("anthropic-secret-99887766"));
        assert!(runtime_text.contains("[REDACTED]"));

        let leaked_crash = format!(
            "panic at request https://generativelanguage.googleapis.com/v1?key={gkey}\nstack: {pat}\n",
            gkey = concat!("AIza", "SySecretKey1234567890"),
            pat = concat!("ghp_", "0123456789abcdefABCDEF"),
        );
        write_crash_report_to(&crash_path, Some(&runtime_path), &leaked_crash);
        let crash_text = std::fs::read_to_string(&crash_path).unwrap();
        assert!(!crash_text.contains("SySecretKey1234567890"));
        assert!(!crash_text.contains("0123456789abcdefABCDEF"));
        assert!(crash_text.contains("[REDACTED]"));

        let mirrored_runtime = std::fs::read_to_string(&runtime_path).unwrap();
        assert!(!mirrored_runtime.contains("SySecretKey1234567890"));
        assert!(mirrored_runtime.contains("CRASH"));
    }
}
