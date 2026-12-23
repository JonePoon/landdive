//! Safe Windows application, folder, and URL launcher for `computer.open`.

use std::{
    env,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Result, bail, ensure};

/// Memory TTL for cached `.lnk` shortcut index across Start Menu and Desktop folders.
const SHORTCUT_INDEX_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
struct CachedShortcutEntry {
    lower_stem: String,
    stem_len: usize,
    path: PathBuf,
}

type ShortcutCacheSlot = Option<(Instant, Vec<CachedShortcutEntry>)>;

static SHORTCUT_CACHE: OnceLock<Mutex<ShortcutCacheSlot>> = OnceLock::new();

/// Strictly allow-listed URI schemes that may be passed to `ShellExecuteW`.
const ALLOWED_SCHEMES: &[&str] = &["http", "https", "ms-settings"];

/// High-risk executable, script, shortcut, archive, and installer extensions blocked from direct execution.
const BLOCKED_EXTENSIONS: &[&str] = &[
    "bat", "cmd", "ps1", "psm1", "psd1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "scr",
    "msi", "msp", "pif", "com", "reg", "inf", "lnk", "url", "cpl", "msc", "jar", "py", "pyw",
    "chm", "iso", "msix",
];

/// Resolve common Chinese and English Windows app and user-folder aliases into
/// concrete executables, `ms-settings:` URIs, or `%USERPROFILE%\...` paths.
pub fn resolve_alias(target: &str) -> String {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "记事本" | "notepad" => "notepad.exe".to_owned(),
        "计算器" | "calc" | "calculator" => "calc.exe".to_owned(),
        "画图" | "mspaint" | "paint" => "mspaint.exe".to_owned(),
        "资源管理器" | "文件管理器" | "explorer" | "file explorer" => "explorer.exe".to_owned(),
        "设置" | "系统设置" | "settings" | "windows settings" => "ms-settings:".to_owned(),
        "任务管理器" | "taskmgr" | "task manager" => "taskmgr.exe".to_owned(),
        "终端" | "terminal" | "wt" | "windows terminal" => "wt.exe".to_owned(),
        "edge" | "微软浏览器" | "msedge" | "microsoft edge" => "msedge.exe".to_owned(),
        "chrome" | "谷歌浏览器" | "google chrome" => "chrome.exe".to_owned(),
        "vscode" | "vs code" | "code" => "code.exe".to_owned(),
        "桌面" | "desktop" => known_user_folder(KnownUserFolder::Desktop),
        "文档" | "我的文档" | "documents" => known_user_folder(KnownUserFolder::Documents),
        "下载" | "downloads" => known_user_folder(KnownUserFolder::Downloads),
        "图片" | "pictures" => known_user_folder(KnownUserFolder::Pictures),
        _ => discover_installed_app(trimmed).unwrap_or_else(|| trimmed.to_owned()),
    }
}

/// Returns `true` when `target` matches a built-in Windows alias or a discoverable local
/// Start Menu / Desktop shortcut (`.lnk`), allowing zero-model 1ms launch for apps like QQ/WeChat.
pub fn can_resolve_app(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() || validate_target(trimmed).is_err() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_builtin = matches!(
        lower.as_str(),
        "记事本"
            | "notepad"
            | "计算器"
            | "calc"
            | "calculator"
            | "画图"
            | "mspaint"
            | "paint"
            | "资源管理器"
            | "文件管理器"
            | "explorer"
            | "file explorer"
            | "设置"
            | "系统设置"
            | "settings"
            | "windows settings"
            | "任务管理器"
            | "taskmgr"
            | "task manager"
            | "终端"
            | "terminal"
            | "wt"
            | "windows terminal"
            | "edge"
            | "微软浏览器"
            | "msedge"
            | "microsoft edge"
            | "chrome"
            | "谷歌浏览器"
            | "google chrome"
            | "vscode"
            | "vs code"
            | "code"
            | "桌面"
            | "desktop"
            | "文档"
            | "我的文档"
            | "documents"
            | "下载"
            | "downloads"
            | "图片"
            | "pictures"
    );
    is_builtin || discover_installed_app(trimmed).is_some()
}

/// Search standard Windows Start Menu and Desktop folders for a matching `.lnk` shortcut
/// using a 60-second in-memory index cache to avoid repeated filesystem walks.
pub fn discover_installed_app(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.contains(['\\', '/', ':']) {
        return None;
    }
    let variants = app_query_variants(trimmed);
    let cache = SHORTCUT_CACHE.get_or_init(|| Mutex::new(None));
    let entries = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let fresh = guard
            .as_ref()
            .filter(|(built_at, _)| now.duration_since(*built_at) < SHORTCUT_INDEX_TTL)
            .map(|(_, entries)| entries.clone());
        if let Some(entries) = fresh {
            entries
        } else {
            let dirs = shortcut_search_dirs();
            let built = build_shortcut_index(&dirs);
            *guard = Some((now, built.clone()));
            built
        }
    };
    match_shortcut_index(&entries, &variants).map(|p| p.to_string_lossy().into_owned())
}

#[derive(Clone, Copy, Debug)]
enum KnownUserFolder {
    Desktop,
    Documents,
    Downloads,
    Pictures,
}

impl KnownUserFolder {
    fn fallback_sub(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Documents => "Documents",
            Self::Downloads => "Downloads",
            Self::Pictures => "Pictures",
        }
    }
}

#[cfg(windows)]
fn resolve_known_folder_guid(folder_id: &windows::core::GUID) -> Option<PathBuf> {
    use windows::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath},
    };

    // SAFETY: `folder_id` is a valid known-folder GUID; returned PWSTR is freed with CoTaskMemFree.
    let pwstr = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    let path_str = unsafe { pwstr.to_string() }.ok();
    // SAFETY: `pwstr` was allocated by `SHGetKnownFolderPath` via COM task allocator.
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    let path_str = path_str?;
    let trimmed = path_str.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

#[cfg(windows)]
fn known_user_folder(kind: KnownUserFolder) -> String {
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Pictures,
    };

    let guid = match kind {
        KnownUserFolder::Desktop => &FOLDERID_Desktop,
        KnownUserFolder::Documents => &FOLDERID_Documents,
        KnownUserFolder::Downloads => &FOLDERID_Downloads,
        KnownUserFolder::Pictures => &FOLDERID_Pictures,
    };
    resolve_known_folder_guid(guid)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| user_folder(kind.fallback_sub()))
}

#[cfg(not(windows))]
fn known_user_folder(kind: KnownUserFolder) -> String {
    user_folder(kind.fallback_sub())
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, candidate: PathBuf) {
    if candidate.as_os_str().is_empty() {
        return;
    }
    if !dirs.iter().any(|existing| existing == &candidate) {
        dirs.push(candidate);
    }
}

fn shortcut_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::{
            FOLDERID_CommonPrograms, FOLDERID_CommonStartMenu, FOLDERID_Desktop, FOLDERID_Programs,
            FOLDERID_PublicDesktop, FOLDERID_StartMenu,
        };
        for guid in [
            &FOLDERID_CommonPrograms,
            &FOLDERID_CommonStartMenu,
            &FOLDERID_Programs,
            &FOLDERID_StartMenu,
            &FOLDERID_Desktop,
            &FOLDERID_PublicDesktop,
        ] {
            if let Some(path) = resolve_known_folder_guid(guid) {
                push_unique_dir(&mut dirs, path);
            }
        }
    }

    if let Some(pd) = env::var_os("ProgramData") {
        push_unique_dir(
            &mut dirs,
            PathBuf::from(pd)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(ad) = env::var_os("APPDATA") {
        push_unique_dir(
            &mut dirs,
            PathBuf::from(ad)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs"),
        );
    }
    if let Some(up) = env::var_os("USERPROFILE") {
        push_unique_dir(&mut dirs, PathBuf::from(up).join("Desktop"));
    }
    if let Some(pub_dir) = env::var_os("PUBLIC") {
        push_unique_dir(&mut dirs, PathBuf::from(pub_dir).join("Desktop"));
    }
    dirs
}

fn app_query_variants(query: &str) -> Vec<String> {
    let q = query.trim().to_ascii_lowercase();
    let mut variants = vec![q.clone()];
    let extras: &[&str] = match q.as_str() {
        "qq" | "腾讯qq" | "qqnt" => &["qq", "腾讯qq", "qqnt"],
        "微信" | "wechat" | "weixin" => &["微信", "wechat", "weixin"],
        "企业微信" | "wecom" | "wxwork" => &["企业微信", "wecom", "wxwork"],
        "钉钉" | "dingtalk" => &["钉钉", "dingtalk"],
        "飞书" | "feishu" | "lark" => &["飞书", "feishu", "lark"],
        "wps" | "wps office" => &["wps office", "wps"],
        "网易云" | "网易云音乐" | "cloudmusic" => &["网易云音乐", "网易云", "cloudmusic"],
        "剪映" | "剪映专业版" | "jianying" => &["剪映专业版", "剪映", "jianyingpro"],
        "steam" => &["steam"],
        "金铲铲" | "金铲铲之战" => &["金铲铲之战", "金铲铲"],
        "英雄联盟" | "lol" => &["英雄联盟", "wegame", "lol"],
        "wegame" => &["wegame"],
        "chrome" | "谷歌浏览器" => &["google chrome", "chrome"],
        "edge" | "微软浏览器" => &["microsoft edge", "edge"],
        _ => &[],
    };
    for &e in extras {
        if !variants.iter().any(|v| v == e) {
            variants.push(e.to_owned());
        }
    }
    variants
}

fn is_uninstaller_name(lower_stem: &str) -> bool {
    lower_stem.contains("卸载")
        || lower_stem.contains("uninstall")
        || lower_stem.contains("uninst")
        || lower_stem.contains("修复")
        || lower_stem.contains("repair")
}

/// Pure shortcut discovery over caller-supplied directories (unit-testable on any OS).
pub fn search_shortcuts_in(dirs: &[PathBuf], query: &str) -> Option<PathBuf> {
    let variants = app_query_variants(query);
    let entries = build_shortcut_index(dirs);
    match_shortcut_index(&entries, &variants)
}

fn build_shortcut_index(dirs: &[PathBuf]) -> Vec<CachedShortcutEntry> {
    let mut entries = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        collect_shortcut_entries(dir, 0, &mut entries);
    }
    entries
}

fn collect_shortcut_entries(dir: &Path, depth: usize, out: &mut Vec<CachedShortcutEntry>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_shortcut_entries(&path, depth + 1, out);
            continue;
        }
        let is_lnk = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"));
        if !is_lnk {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower_stem = stem.trim().to_ascii_lowercase();
        if lower_stem.is_empty() || is_uninstaller_name(&lower_stem) {
            continue;
        }
        let stem_len = lower_stem.chars().count();
        out.push(CachedShortcutEntry {
            lower_stem,
            stem_len,
            path,
        });
    }
}

fn match_shortcut_index(
    entries: &[CachedShortcutEntry],
    variants: &[String],
) -> Option<PathBuf> {
    let mut best: Option<(u8, usize, PathBuf)> = None;
    for entry in entries {
        let mut rank: Option<u8> = None;
        for v in variants {
            if entry.lower_stem == *v {
                rank = Some(0);
                break;
            }
            if entry.lower_stem.starts_with(v) {
                rank = Some(rank.map_or(1, |r| r.min(1)));
            } else if v.chars().count() >= 2 && entry.lower_stem.contains(v) {
                rank = Some(rank.map_or(2, |r| r.min(2)));
            }
        }
        if let Some(r) = rank {
            let better = match &best {
                None => true,
                Some((br, blen, _)) => (r, entry.stem_len) < (*br, *blen),
            };
            if better {
                best = Some((r, entry.stem_len, entry.path.clone()));
            }
        }
    }
    best.map(|(_, _, path)| path)
}

#[cfg(test)]
struct ShortcutIndexCache {
    ttl: Duration,
    slot: ShortcutCacheSlot,
}

#[cfg(test)]
impl ShortcutIndexCache {
    fn new(ttl: Duration) -> Self {
        Self { ttl, slot: None }
    }

    fn lookup_at(
        &mut self,
        now: Instant,
        dirs: &[PathBuf],
        query: &str,
        builds: &mut usize,
    ) -> Option<PathBuf> {
        let needs_rebuild = match &self.slot {
            Some((built_at, _)) => now.duration_since(*built_at) >= self.ttl,
            None => true,
        };
        if needs_rebuild {
            *builds += 1;
            self.slot = Some((now, build_shortcut_index(dirs)));
        }
        let entries = &self.slot.as_ref()?.1;
        match_shortcut_index(entries, &app_query_variants(query))
    }
}

fn user_folder(sub: &str) -> String {
    let base = env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join(sub).to_string_lossy().into_owned()
}

/// Extract an RFC 3986 URI scheme (`^[a-zA-Z][a-zA-Z0-9+.-]+:`) while distinguishing
/// single-letter Windows drive prefixes (`C:\...`, `D:/...`).
fn extract_uri_scheme(input: &str) -> Option<&str> {
    let colon_idx = input.find(':')?;
    let prefix = &input[..colon_idx];
    // Path separators before ':' mean this is a filesystem path, not a URI scheme.
    if prefix.len() < 2 || prefix.contains(['\\', '/']) {
        return None;
    }
    let bytes = prefix.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    if bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        Some(prefix)
    } else {
        None
    }
}

fn is_allowed_uri(unquoted: &str) -> bool {
    let lower = unquoted.to_ascii_lowercase();
    (lower.starts_with("http://") && lower.len() > "http://".len())
        || (lower.starts_with("https://") && lower.len() > "https://".len())
        || lower.starts_with("ms-settings:")
}

/// Validate a `computer.open` target before launching it.
///
/// Enforces a strict URI scheme allowlist (`http:`, `https:`, `ms-settings:`), rejects
/// UNC shares, control characters, NTFS Alternate Data Streams, and direct execution of
/// high-risk script/shortcut/installer extensions (`.bat`, `.cmd`, `.ps1`, `.lnk`, `.url`,
/// `.cpl`, `.msc`, `.jar`, `.py`, `.chm`, `.iso`, `.msix`, etc.).
pub fn validate_target(target: &str) -> Result<()> {
    let trimmed = target.trim();
    ensure!(!trimmed.is_empty(), "Empty open target");
    ensure!(trimmed.len() <= 2048, "Open target is too long");
    ensure!(
        !target.chars().any(char::is_control),
        "Open target contains control characters"
    );

    let unquoted = trimmed
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();
    ensure!(!unquoted.is_empty(), "Empty open target");
    ensure!(
        !unquoted.starts_with(r"\\") && !unquoted.starts_with("//"),
        "Blocked UNC/network share path in open target"
    );

    let lower = unquoted.to_ascii_lowercase();
    if let Some(scheme) = extract_uri_scheme(unquoted) {
        let scheme_lower = scheme.to_ascii_lowercase();
        ensure!(
            ALLOWED_SCHEMES.contains(&scheme_lower.as_str()),
            "Blocked non-allowlisted URI scheme in open target: {scheme}:"
        );
        if scheme_lower == "http" || scheme_lower == "https" {
            let expected_prefix = format!("{scheme_lower}://");
            ensure!(
                lower.starts_with(&expected_prefix) && lower.len() > expected_prefix.len(),
                "Malformed web URL in open target"
            );
            return Ok(());
        }
        // `ms-settings:` URI allowlisted.
        return Ok(());
    }

    // Reject colons outside a valid single-letter Windows drive prefix (blocks NTFS ADS
    // like `C:\Temp\file.txt:$DATA` and malformed protocol attempts).
    let after_drive = if unquoted.len() >= 2
        && unquoted.as_bytes()[0].is_ascii_alphabetic()
        && unquoted.as_bytes()[1] == b':'
    {
        &unquoted[2..]
    } else {
        unquoted
    };
    ensure!(
        !after_drive.contains(':'),
        "Blocked colon/NTFS Alternate Data Stream in open target"
    );

    // Extract both the full string, the quoted leading executable path (handles spaces such as
    // `"C:\Program Files\evil.bat" arg`), and the first whitespace token so no quoting/argument
    // combination can bypass extension filtering.
    let quoted_first = extract_leading_token(trimmed);
    let ws_first = unquoted.split_whitespace().next().unwrap_or(unquoted);
    for candidate in [trimmed, unquoted, quoted_first, ws_first] {
        let stripped = candidate
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        if let Some(ext) = extract_extension(stripped)
            && BLOCKED_EXTENSIONS.contains(&ext.as_str())
        {
            bail!("Blocked high-risk executable/script extension: .{ext}");
        }
    }

    Ok(())
}

/// Prevent Windows `ShellExecuteW` from implicitly completing missing extensions via `PATHEXT`
/// (which could silently resolve `"foo"` or `"C:\dir\foo"` to `"foo.bat"` / `"foo.cmd"` / `"foo.vbs"`).
///
/// - Allowlisted URIs (`http://`, `https://`, `ms-settings:`) pass through unchanged.
/// - Existing directories pass through unchanged.
/// - Targets that already carry an explicit (validated) extension pass through unchanged.
/// - Extensionless targets with path separators are rejected unless they are existing directories.
/// - Extensionless bare names are resolved strictly to `<name>.exe` inside `search_dirs` only;
///   script extensions are never implicitly completed.
pub fn resolve_without_implicit_extension(target: &str, search_dirs: &[PathBuf]) -> Result<String> {
    let unquoted = target.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if is_allowed_uri(unquoted) {
        return Ok(unquoted.to_owned());
    }
    let path = Path::new(unquoted);
    if path.is_dir() {
        return Ok(unquoted.to_owned());
    }
    if extract_extension(unquoted).is_some() {
        return Ok(unquoted.to_owned());
    }
    if unquoted.contains(['\\', '/', ':']) {
        bail!(
            "Blocked path without explicit safe extension (implicit PATHEXT completion disabled): {unquoted}"
        );
    }
    let exe_name = format!("{unquoted}.exe");
    for dir in search_dirs {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Ok(candidate.to_string_lossy().into_owned());
        }
    }
    bail!(
        "Blocked extensionless target '{unquoted}': no matching .exe found (implicit PATHEXT script completion disabled)"
    )
}

fn system_path_dirs() -> Vec<PathBuf> {
    env::var_os("PATH")
        .map(|raw| env::split_paths(&raw).collect())
        .unwrap_or_default()
}

fn extract_leading_token(input: &str) -> &str {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix('"')
        && let Some(end) = rest.find('"')
    {
        return &rest[..end];
    }
    if let Some(rest) = trimmed.strip_prefix('\'')
        && let Some(end) = rest.find('\'')
    {
        return &rest[..end];
    }
    trimmed.split_whitespace().next().unwrap_or(trimmed)
}

fn extract_extension(path: &str) -> Option<String> {
    let file_name = path.rsplit(['\\', '/']).next()?;
    // Strip NTFS Alternate Data Streams (`evil.bat:$DATA` / `evil.ps1:hidden`) before extension lookup.
    let without_ads = file_name.split(':').next().unwrap_or(file_name);
    let clean_name = without_ads.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let (_, ext) = clean_name.rsplit_once('.')?;
    let clean = ext.trim_end_matches('.');
    (!clean.is_empty()).then(|| clean.to_ascii_lowercase())
}

/// Resolve aliases, validate safety, and open the target via Win32 `ShellExecuteW`.
///
/// Returns the resolved target string on success.
pub fn open_target(target: &str) -> Result<String> {
    validate_target(target)?;
    let resolved = resolve_alias(target);
    validate_target(&resolved)?;
    let resolved = resolve_without_implicit_extension(&resolved, &system_path_dirs())?;
    validate_target(&resolved)?;

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
            core::{PCWSTR, w},
        };

        let wide: Vec<u16> = std::ffi::OsStr::new(&resolved)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `wide` is NUL-terminated and outlives the ShellExecuteW call.
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = result.0 as isize;
        ensure!(
            code > 32,
            "Windows ShellExecuteW failed to open '{resolved}' (code {code})"
        );
        Ok(resolved)
    }

    #[cfg(not(windows))]
    {
        let _ = resolved;
        bail!("computer.open is only supported on Windows")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_chinese_and_english_app_and_folder_aliases() {
        assert_eq!(resolve_alias("记事本"), "notepad.exe");
        assert_eq!(resolve_alias("  Notepad  "), "notepad.exe");
        assert_eq!(resolve_alias("计算器"), "calc.exe");
        assert_eq!(resolve_alias("calculator"), "calc.exe");
        assert_eq!(resolve_alias("画图"), "mspaint.exe");
        assert_eq!(resolve_alias("paint"), "mspaint.exe");
        assert_eq!(resolve_alias("资源管理器"), "explorer.exe");
        assert_eq!(resolve_alias("文件管理器"), "explorer.exe");
        assert_eq!(resolve_alias("设置"), "ms-settings:");
        assert_eq!(resolve_alias("系统设置"), "ms-settings:");
        assert_eq!(resolve_alias("settings"), "ms-settings:");
        assert_eq!(resolve_alias("任务管理器"), "taskmgr.exe");
        assert_eq!(resolve_alias("终端"), "wt.exe");
        assert_eq!(resolve_alias("微软浏览器"), "msedge.exe");
        assert_eq!(resolve_alias("chrome"), "chrome.exe");
        assert_eq!(resolve_alias("vscode"), "code.exe");

        // Known folders may be redirected (e.g. OneDrive or custom Desktop drive like `C:\Desk`),
        // so verify they resolve to valid non-empty absolute paths (and match the expected folder
        // name when not redirected).
        for alias in ["桌面", "documents", "下载", "图片"] {
            let resolved = resolve_alias(alias);
            assert!(
                !resolved.is_empty(),
                "expected non-empty path for folder alias `{alias}`"
            );
            assert!(
                Path::new(&resolved).is_absolute() || resolved.contains(['\\', '/']),
                "expected filesystem path for `{alias}`, got `{resolved}`"
            );
            #[cfg(windows)]
            assert!(
                Path::new(&resolved).is_dir() || resolved.ends_with("Desktop") || resolved.ends_with("Documents") || resolved.ends_with("Downloads") || resolved.ends_with("Pictures"),
                "expected resolved Windows known folder for `{alias}` to exist or match fallback, got `{resolved}`"
            );
        }

        assert_eq!(
            resolve_alias("https://example.com"),
            "https://example.com"
        );
    }

    #[test]
    fn validates_safe_targets_and_blocks_dangerous_protocols_and_scripts() {
        for safe in [
            "notepad.exe",
            "ms-settings:",
            "ms-settings:display",
            "https://www.bing.com/search?q=rust",
            "https://cdn.example.com/app.js",
            r"C:\Users\demo\Documents",
            "记事本",
        ] {
            assert!(
                validate_target(safe).is_ok(),
                "expected safe target '{safe}' to pass"
            );
        }

        for blocked in [
            "",
            "   ",
            "notepad.exe\nwhoami",
            "notepad.exe\0",
            "file:///C:/Windows/System32/cmd.exe",
            "FILE://server/share/run.exe",
            "javascript:alert(1)",
            "ms-msdt:/id PCWDiagnostic",
            "search-ms:query=test",
            r"C:\temp\payload.bat",
            r"C:\temp\payload.CMD",
            "deploy.ps1",
            "evil.vbs",
            "dropper.js",
            "dropper.jse",
            "script.wsf",
            "shell.hta",
            "fake.scr",
            "installer.msi",
            "\"evil.bat\"",
            "evil.ps1 -NoProfile",
            // Strict URI scheme allowlist blocks non-http/https/ms-settings schemes
            "ftp://example.com/payload.exe",
            "mailto:user@example.com",
            "ms-word:ofe|u|https://evil.example/doc.docx",
            "vscode://file/C:/Windows/System32",
            "custom-app://run",
            "http:relative-malformed",
            // Newly added high-risk extensions
            r"C:\Users\demo\Desktop\evil.lnk",
            r"C:\Users\demo\Desktop\phish.url",
            r"C:\Windows\System32\appwiz.cpl",
            r"C:\Windows\System32\compmgmt.msc",
            r"C:\Temp\dropper.jar",
            r"C:\Temp\script.py",
            r"C:\Temp\manual.chm",
            r"C:\Temp\mount.iso",
            r"C:\Temp\bundle.msix",
            // NTFS ADS on non-blocked extension is also rejected
            r"C:\Temp\notes.txt:hidden_stream",
        ] {
            assert!(
                validate_target(blocked).is_err(),
                "expected dangerous target '{blocked}' to be blocked"
            );
        }
    }

    #[test]
    fn disables_implicit_pathext_script_completion_while_allowing_dirs_uris_and_explicit_exe() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("evil.bat"), "@echo off\n").unwrap();
        std::fs::write(dir.path().join("evil.cmd"), "@echo off\n").unwrap();
        std::fs::write(dir.path().join("safeapp.exe"), b"MZ").unwrap();

        let search_dirs = vec![dir.path().to_path_buf()];

        // Path without extension must NOT implicitly complete to evil.bat/evil.cmd.
        let path_no_ext = dir.path().join("evil").to_string_lossy().into_owned();
        assert!(resolve_without_implicit_extension(&path_no_ext, &search_dirs).is_err());

        // Bare name whose only match is evil.bat / evil.cmd must be blocked.
        assert!(resolve_without_implicit_extension("evil", &search_dirs).is_err());

        // Bare name that matches an explicit `.exe` resolves to that `.exe` path only.
        let resolved_exe = resolve_without_implicit_extension("safeapp", &search_dirs).unwrap();
        assert!(resolved_exe.ends_with("safeapp.exe"));

        // Existing directory and allowlisted URIs remain allowed.
        let dir_str = dir.path().to_string_lossy().into_owned();
        assert_eq!(
            resolve_without_implicit_extension(&dir_str, &search_dirs).unwrap(),
            dir_str
        );
        assert_eq!(
            resolve_without_implicit_extension("https://example.com", &search_dirs).unwrap(),
            "https://example.com"
        );
        assert_eq!(
            resolve_without_implicit_extension("ms-settings:display", &search_dirs).unwrap(),
            "ms-settings:display"
        );
    }

    #[test]
    fn shortcut_index_cache_reuses_entries_within_ttl_and_refreshes_after_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let wechat = dir.path().join("微信.lnk");
        let uninstall = dir.path().join("卸载微信.lnk");
        std::fs::write(&wechat, b"lnk").unwrap();
        std::fs::write(&uninstall, b"lnk").unwrap();

        let dirs = vec![dir.path().to_path_buf()];
        let t0 = Instant::now();
        let mut cache = ShortcutIndexCache::new(SHORTCUT_INDEX_TTL);
        let mut builds = 0usize;

        assert_eq!(cache.lookup_at(t0, &dirs, "微信", &mut builds), Some(wechat.clone()));
        assert_eq!(builds, 1);

        // Add another shortcut while cache is still fresh (< 60s): index must not rescan.
        let qq = dir.path().join("QQ.lnk");
        std::fs::write(&qq, b"lnk").unwrap();
        assert_eq!(
            cache.lookup_at(t0 + Duration::from_secs(30), &dirs, "wechat", &mut builds),
            Some(wechat)
        );
        assert_eq!(
            cache.lookup_at(t0 + Duration::from_secs(59), &dirs, "qq", &mut builds),
            None
        );
        assert_eq!(builds, 1);

        // After TTL expires (>= 60s), cache rebuilds and picks up the new shortcut.
        assert_eq!(
            cache.lookup_at(t0 + SHORTCUT_INDEX_TTL, &dirs, "qq", &mut builds),
            Some(qq)
        );
        assert_eq!(builds, 2);
    }

    #[cfg(windows)]
    #[test]
    fn windows_known_folder_and_shortcut_dirs_resolve_non_empty_paths() {
        let desktop = known_user_folder(KnownUserFolder::Desktop);
        assert!(Path::new(&desktop).is_absolute(), "desktop={desktop}");
        let dirs = shortcut_search_dirs();
        assert!(!dirs.is_empty());
        // Deduplication ensures no identical paths are walked twice.
        for (i, d) in dirs.iter().enumerate() {
            assert!(!dirs[i + 1..].contains(d), "duplicate shortcut dir: {d:?}");
        }
    }
}
