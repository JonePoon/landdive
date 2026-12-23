//! Release update checking, SHA-256 verification, and platform self-update support.
//!
//! Checks GitHub Releases for newer versions of Landdive, verifies downloaded
//! installers against the release's `SHA256SUMS` (or `SHA256SUMS.txt`) manifest
//! before executing anything, reserves an optional offline signature manifest hook
//! (`SHA256SUMS.minisig`), and supports seamless silent upgrades on Windows (via
//! Landdive's Inno Setup installer) and Linux AppImage builds.

use std::cmp::Ordering;
use std::env;
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::default_state_dir;

/// Current Landdive version compiled into this binary.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default GitHub Releases API endpoint for latest stable release metadata.
pub const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/JonePoon/landdive/releases/latest";

/// Public releases page for manual downloads and release notes.
pub const RELEASES_PAGE_URL: &str = "https://github.com/JonePoon/landdive/releases/latest";

/// Supported SHA-256 checksum manifest asset filenames (checked in preference order).
pub const CHECKSUM_ASSET_NAMES: &[&str] = &["SHA256SUMS", "SHA256SUMS.txt"];

/// Reserved optional detached signature manifest asset filenames (`minisign` format).
pub const SIGNATURE_ASSET_NAMES: &[&str] = &["SHA256SUMS.minisig", "SHA256SUMS.txt.minisig"];

/// Primary environment variable to disable background auto-update checks.
pub const ENV_NO_AUTO_UPDATE: &str = "LANDDIVE_NO_AUTO_UPDATE";

/// Legacy environment variable retained as a fallback for `LANDDIVE_NO_AUTO_UPDATE`.
pub const LEGACY_ENV_NO_AUTO_UPDATE: &str = "FREEFALL_NO_AUTO_UPDATE";

/// Primary environment variable to override the GitHub Releases API endpoint.
pub const ENV_UPDATE_URL: &str = "LANDDIVE_UPDATE_URL";

/// Legacy environment variable retained as a fallback for `LANDDIVE_UPDATE_URL`.
pub const LEGACY_ENV_UPDATE_URL: &str = "FREEFALL_UPDATE_URL";

/// Initial delay before running the automatic background update check in `--bar`.
pub const AUTO_CHECK_INITIAL_DELAY: Duration = Duration::from_secs(5);

/// Interval between periodic automatic update checks while `--bar` stays open.
pub const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const METADATA_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_CHECKSUMS_BYTES: usize = 256 * 1024;
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);
const STALE_STAGED_AGE: Duration = Duration::from_secs(24 * 60 * 60);

const TRUSTED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Parsed Semantic Version (`major.minor.patch[-prerelease]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Option<String>,
}

impl Version {
    pub fn current() -> Result<Self> {
        Self::parse(CURRENT_VERSION)
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let without_build = without_v
            .split_once('+')
            .map_or(without_v, |(core, _)| core);
        let (core, prerelease) = match without_build.split_once('-') {
            Some((core, pre)) => {
                ensure!(
                    !pre.is_empty() && !pre.split('.').any(str::is_empty),
                    "Invalid prerelease version: {raw:?}"
                );
                (core, Some(pre.to_owned()))
            }
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parse_numeric_part(parts.next(), raw)?;
        let minor = parse_numeric_part(parts.next(), raw)?;
        let patch = parse_numeric_part(parts.next(), raw)?;
        ensure!(parts.next().is_none(), "Invalid version string: {raw:?}");
        Ok(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        self.prerelease.is_some()
    }
}

fn parse_numeric_part(part: Option<&str>, raw: &str) -> Result<u64> {
    let text = part.ok_or_else(|| anyhow!("Invalid version string: {raw:?}"))?;
    ensure!(
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()),
        "Invalid version string: {raw:?}"
    );
    text.parse::<u64>()
        .with_context(|| format!("Invalid version component in {raw:?}"))
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.prerelease {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| {
                compare_prerelease(self.prerelease.as_deref(), other.prerelease.as_deref())
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let mut a_parts = a.split('.');
            let mut b_parts = b.split('.');
            loop {
                match (a_parts.next(), b_parts.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(ap), Some(bp)) => {
                        let a_num = ap.parse::<u64>().ok();
                        let b_num = bp.parse::<u64>().ok();
                        let ord = match (a_num, b_num) {
                            (Some(an), Some(bn)) => an.cmp(&bn),
                            (Some(_), None) => Ordering::Less,
                            (None, Some(_)) => Ordering::Greater,
                            (None, None) => ap.cmp(bp),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

/// How this Landdive binary was installed, which determines how updates are applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// Installed via Landdive's Windows Inno Setup installer (`Landdive-*-x86_64-setup.exe`).
    WindowsInstaller {
        install_dir: PathBuf,
        per_machine: bool,
    },
    /// Standalone/portable Windows binary (e.g. extracted from the `.zip` archive).
    WindowsPortable,
    /// Managed by Scoop on Windows.
    WindowsScoop,
    /// Running from a Linux AppImage.
    LinuxAppImage { path: PathBuf },
    /// Managed by an external package manager (Nix, apt, dnf, AUR, Cargo dev build, etc.).
    PackageManaged { hint: String },
}

impl InstallKind {
    /// Detect how the currently running executable was installed.
    pub fn detect() -> Self {
        let exe_path = env::current_exe().unwrap_or_default();
        let appimage_env = env::var_os("APPIMAGE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let program_files = windows_program_files_dirs();
        detect_install_kind_for(
            &exe_path,
            cfg!(windows),
            appimage_env.as_deref(),
            &program_files,
        )
    }

    /// Whether Landdive can download and invoke an installer/replacement directly.
    pub fn can_self_update(&self) -> bool {
        matches!(
            self,
            Self::WindowsInstaller { .. } | Self::WindowsPortable | Self::LinuxAppImage { .. }
        )
    }

    /// Whether the update runs silently in place and restarts Landdive automatically.
    pub fn is_silent_auto_install(&self) -> bool {
        matches!(
            self,
            Self::WindowsInstaller { .. } | Self::LinuxAppImage { .. }
        )
    }

    /// User-facing primary button label for applying an available update.
    pub fn action_label(&self) -> &'static str {
        match self {
            Self::WindowsInstaller { .. } | Self::LinuxAppImage { .. } => "Update & restart",
            Self::WindowsPortable => "Run installer",
            Self::WindowsScoop | Self::PackageManaged { .. } => "Release notes",
        }
    }

    /// Release asset filename expected on GitHub Releases for this install kind.
    pub fn asset_name_for(&self, version: &Version) -> Option<String> {
        match self {
            Self::WindowsInstaller { .. } | Self::WindowsPortable => {
                Some(format!("Landdive-{version}-x86_64-setup.exe"))
            }
            Self::LinuxAppImage { .. } => Some(format!("Landdive-{version}-x86_64.AppImage")),
            Self::WindowsScoop | Self::PackageManaged { .. } => None,
        }
    }

    /// Short hint explaining how to upgrade when external tooling manages this install.
    pub fn management_hint(&self) -> Option<&str> {
        match self {
            Self::WindowsScoop => Some("Run `scoop update landdive` in PowerShell."),
            Self::PackageManaged { hint } => Some(hint.as_str()),
            Self::WindowsInstaller { .. } | Self::WindowsPortable | Self::LinuxAppImage { .. } => {
                None
            }
        }
    }
}

fn windows_program_files_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(val) = env::var_os(key).filter(|v| !v.is_empty()) {
            dirs.push(PathBuf::from(val));
        }
    }
    dirs
}

pub(crate) fn detect_install_kind_for(
    exe_path: &Path,
    is_windows: bool,
    appimage_env: Option<&Path>,
    program_files_dirs: &[PathBuf],
) -> InstallKind {
    let raw = exe_path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();

    if is_windows {
        let normalized = lower.replace('/', "\\");
        if normalized.contains("\\scoop\\apps\\landdive\\")
            || normalized.contains("\\scoop\\apps\\freefall\\")
        {
            return InstallKind::WindowsScoop;
        }
        if normalized.contains("\\target\\debug\\")
            || normalized.contains("\\target\\release\\")
            || normalized.contains("\\target\\x86_64-pc-windows-")
        {
            return InstallKind::PackageManaged {
                hint: "Running from a local Cargo build.".to_owned(),
            };
        }
        if let Some(dir) = exe_path.parent()
            && has_inno_uninstaller(dir)
        {
            let dir_lower = dir
                .to_string_lossy()
                .to_ascii_lowercase()
                .replace('/', "\\");
            let per_machine = program_files_dirs.iter().any(|pf| {
                let pf_lower = pf.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
                !pf_lower.is_empty() && dir_lower.starts_with(&pf_lower)
            });
            return InstallKind::WindowsInstaller {
                install_dir: dir.to_path_buf(),
                per_machine,
            };
        }
        return InstallKind::WindowsPortable;
    }

    if let Some(appimage) = appimage_env
        && !appimage.as_os_str().is_empty()
    {
        return InstallKind::LinuxAppImage {
            path: appimage.to_path_buf(),
        };
    }

    if raw.starts_with("/nix/store/") {
        return InstallKind::PackageManaged {
            hint: "Update via your Nix flake or GitHub Releases (https://github.com/JonePoon/landdive/releases)."
                .to_owned(),
        };
    }
    if lower.contains("/target/debug/")
        || lower.contains("/target/release/")
        || lower.contains("/target/x86_64-unknown-linux-")
    {
        return InstallKind::PackageManaged {
            hint: "Running from a local Cargo build.".to_owned(),
        };
    }
    if raw.starts_with("/usr/") {
        return InstallKind::PackageManaged {
            hint: "Update using your system package manager or GitHub Releases.".to_owned(),
        };
    }
    InstallKind::PackageManaged {
        hint: "Download the latest Landdive release from GitHub Releases.".to_owned(),
    }
}

fn has_inno_uninstaller(dir: &Path) -> bool {
    if dir.join("unins000.exe").is_file() {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let lower = name.to_string_lossy().to_ascii_lowercase();
        lower.starts_with("unins") && lower.ends_with(".exe") && entry.path().is_file()
    })
}

/// Downloadable release asset metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: Option<u64>,
}

/// Detected optional offline detached signature asset (`SHA256SUMS.minisig`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachedSignatureAsset {
    pub name: String,
    pub download_url: String,
}

/// Parsed fields of a minisign detached signature manifest (`SHA256SUMS.minisig`).
///
/// Reserved offline-verification hook: parses the standard 2-line or 4-line
/// minisign format so future releases can bind `SHA256SUMS` to a pinned
/// Landdive release signing key without breaking manifest compatibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetachedSignatureManifest {
    pub untrusted_comment: String,
    pub signature_line: String,
    pub trusted_comment: Option<String>,
    pub global_signature: Option<String>,
}

/// Summary of the latest release reported by GitHub Releases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: Version,
    pub html_url: String,
    pub notes: String,
    pub checksums_url: Option<String>,
    pub asset: Option<UpdateAsset>,
}

impl ReleaseInfo {
    /// Whether this release can be downloaded and verified automatically.
    pub fn has_verifiable_asset(&self) -> bool {
        self.asset.is_some() && self.checksums_url.is_some()
    }
}

/// Result of checking for a newer Landdive release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current: Version,
        latest: Version,
    },
    Available {
        current: Version,
        release: ReleaseInfo,
        install_kind: InstallKind,
    },
}

/// Progress states emitted while downloading, verifying, and launching an update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateProgress {
    FetchingChecksums,
    Downloading { downloaded: u64, total: Option<u64> },
    Verifying,
    Launching,
}

/// Post-launch instruction for the caller after an update starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// An in-place installer/relaunch has been spawned; this process should exit cleanly now.
    ExitForInstaller,
    /// An interactive installer wizard was launched (e.g. from a portable Windows binary).
    LaunchedInteractiveInstaller,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

fn parse_bool_env_flag(raw: &str) -> bool {
    let v = raw.trim();
    !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
}

pub(crate) fn env_disables_auto_update_from(
    landdive_val: Option<&str>,
    legacy_val: Option<&str>,
) -> bool {
    if let Some(primary) = landdive_val.map(str::trim).filter(|v| !v.is_empty()) {
        return parse_bool_env_flag(primary);
    }
    legacy_val
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .is_some_and(parse_bool_env_flag)
}

/// Returns whether automatic background update checks are disabled via environment.
///
/// Checks `LANDDIVE_NO_AUTO_UPDATE` first and falls back to legacy
/// `FREEFALL_NO_AUTO_UPDATE` for backward compatibility.
pub fn env_disables_auto_update() -> bool {
    let primary = env::var(ENV_NO_AUTO_UPDATE).ok();
    let legacy = env::var(LEGACY_ENV_NO_AUTO_UPDATE).ok();
    env_disables_auto_update_from(primary.as_deref(), legacy.as_deref())
}

pub(crate) fn configured_release_api_url_from(
    landdive_url: Option<&str>,
    legacy_url: Option<&str>,
) -> (String, bool) {
    if let Some(url) = landdive_url.map(str::trim).filter(|v| !v.is_empty()) {
        return (url.to_owned(), true);
    }
    if let Some(url) = legacy_url.map(str::trim).filter(|v| !v.is_empty()) {
        return (url.to_owned(), true);
    }
    (DEFAULT_RELEASE_API_URL.to_owned(), false)
}

/// Environment variables consulted, in order, for an optional GitHub token. This
/// matches the precedence the `gh` CLI uses for github.com.
const GITHUB_TOKEN_ENV_VARS: &[&str] = &["GH_TOKEN", "GITHUB_TOKEN"];

/// Optional GitHub credential used only for the `api.github.com` metadata request.
///
/// The token is never sent to `LANDDIVE_UPDATE_URL` (or legacy `FREEFALL_UPDATE_URL`),
/// the `github.com` release page, `SHA256SUMS`, or installer downloads. Landdive
/// deliberately does not spawn `gh auth token`: from a GUI bar that can hang, pop a
/// keyring unlock prompt, or miss the user's shell `PATH`, while the `github.com`
/// fallback below already keeps update checks working without any credential.
#[derive(Clone)]
pub(crate) struct GithubToken {
    header: HeaderValue,
    env_var: &'static str,
}

impl fmt::Debug for GithubToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GithubToken({} = [REDACTED])", self.env_var)
    }
}

impl GithubToken {
    /// Read the first usable token from `GH_TOKEN` or `GITHUB_TOKEN`.
    ///
    /// Empty, whitespace-only, or malformed values (anything other than printable
    /// ASCII, including embedded newlines or control characters) are skipped so a
    /// stray character can never become an invalid header.
    fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        GITHUB_TOKEN_ENV_VARS.iter().find_map(|&env_var| {
            let raw = lookup(env_var)?;
            let token = raw.trim();
            if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
                return None;
            }
            let mut header = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
            header.set_sensitive(true);
            Some(Self { header, env_var })
        })
    }
}

/// How the metadata request authenticates, which also decides what advice a
/// rate-limit error may give.
#[derive(Clone, Debug)]
pub(crate) enum ApiAuth {
    /// Custom update origin: GitHub credentials are never sent and never suggested.
    Unsupported,
    /// GitHub API without a token (60 requests/hour per IP address).
    Anonymous,
    /// GitHub API with a token from the environment.
    Token(GithubToken),
}

impl ApiAuth {
    fn token(&self) -> Option<&GithubToken> {
        match self {
            Self::Token(token) => Some(token),
            Self::Unsupported | Self::Anonymous => None,
        }
    }
}

/// Where release metadata comes from.
#[derive(Clone, Debug)]
pub(crate) struct ReleaseSource {
    /// GitHub-Releases-API-shaped JSON endpoint for the latest release.
    api_url: String,
    /// Human label used in error messages for `api_url`.
    api_label: String,
    /// A `…/releases/latest` page that redirects to the latest tag. Used when the API
    /// request fails (e.g. the anonymous 60 requests/hour limit). `None` disables it.
    web_latest_url: Option<String>,
    /// Allow non-GitHub HTTPS hosts and loopback HTTP (custom update origins only).
    allow_custom_origin: bool,
    /// Credential mode; a token is attached only to the `api_url` request.
    auth: ApiAuth,
}

fn custom_api_label(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| format!("Update server {h}")))
        .unwrap_or_else(|| "Update server".to_owned())
}

impl ReleaseSource {
    fn from_env() -> Self {
        Self::from_lookup(&|key| env::var(key).ok())
    }

    fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        let primary = lookup(ENV_UPDATE_URL);
        let legacy = lookup(LEGACY_ENV_UPDATE_URL);
        let (api_url, is_custom) =
            configured_release_api_url_from(primary.as_deref(), legacy.as_deref());
        if is_custom {
            // A custom origin is never sent GitHub credentials and never silently
            // replaced by github.com.
            let api_label = custom_api_label(&api_url);
            return Self {
                api_url,
                api_label,
                web_latest_url: None,
                allow_custom_origin: true,
                auth: ApiAuth::Unsupported,
            };
        }
        Self {
            api_url,
            api_label: "GitHub API".to_owned(),
            web_latest_url: Some(RELEASES_PAGE_URL.to_owned()),
            allow_custom_origin: false,
            auth: GithubToken::from_lookup(lookup).map_or(ApiAuth::Anonymous, ApiAuth::Token),
        }
    }
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    build_http_client_with_redirects(timeout, reqwest::redirect::Policy::default())
}

fn build_http_client_with_redirects(
    timeout: Duration,
    redirects: reqwest::redirect::Policy,
) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("landdive/{CURRENT_VERSION}"))
        .timeout(timeout)
        .redirect(redirects)
        .build()
        .context("Building HTTP client for Landdive update check")
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(x, y)| x.eq_ignore_ascii_case(y))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Follow redirects only within the origin of the first request, so release metadata
/// (and any credential on it) can never be handed to another host.
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let previous = attempt.previous();
        if previous.len() > 5 {
            return attempt.error("too many redirects");
        }
        match previous.first() {
            Some(first) if same_origin(first, attempt.url()) => attempt.follow(),
            _ => attempt.stop(),
        }
    })
}

pub(crate) fn validate_download_url(url: &str, allow_custom_origin: bool) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("Invalid update URL: {url}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("Update URL missing host: {url}"))?
        .to_ascii_lowercase();
    if allow_custom_origin {
        let is_loopback = host == "127.0.0.1" || host == "localhost" || host == "::1";
        ensure!(
            parsed.scheme() == "https" || (parsed.scheme() == "http" && is_loopback),
            "Refusing insecure update URL: {url}"
        );
        return Ok(parsed);
    }
    ensure!(
        parsed.scheme() == "https",
        "Refusing non-HTTPS update URL: {url}"
    );
    let trusted = TRUSTED_DOWNLOAD_HOSTS
        .iter()
        .any(|allowed| host == *allowed)
        || host.ends_with(".githubusercontent.com");
    ensure!(trusted, "Refusing untrusted update host: {host}");
    Ok(parsed)
}

fn find_checksums_asset(assets: &[GithubAsset]) -> Option<&GithubAsset> {
    for candidate in CHECKSUM_ASSET_NAMES {
        if let Some(asset) = assets.iter().find(|a| a.name == *candidate) {
            return Some(asset);
        }
    }
    None
}

fn detect_signature_asset(assets: &[GithubAsset]) -> Option<DetachedSignatureAsset> {
    for candidate in SIGNATURE_ASSET_NAMES {
        if let Some(asset) = assets.iter().find(|a| a.name == *candidate) {
            return Some(DetachedSignatureAsset {
                name: asset.name.clone(),
                download_url: asset.browser_download_url.clone(),
            });
        }
    }
    None
}

/// Detect whether a release asset list includes a reserved offline signature manifest
/// (e.g. `SHA256SUMS.minisig`) and return its metadata.
pub fn find_signature_manifest_asset<'a>(
    assets: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<DetachedSignatureAsset> {
    let items: Vec<(&'a str, &'a str)> = assets.into_iter().collect();
    for candidate in SIGNATURE_ASSET_NAMES {
        if let Some((name, url)) = items.iter().find(|(n, _)| *n == *candidate) {
            return Some(DetachedSignatureAsset {
                name: (*name).to_owned(),
                download_url: (*url).to_owned(),
            });
        }
    }
    None
}

/// Parse an optional `SHA256SUMS.minisig` detached signature manifest.
///
/// Validates the structural fields (`untrusted comment`, primary base64 signature,
/// optional `trusted comment` + global signature) as an offline-signature hook.
pub fn parse_minisig_manifest(content: &str) -> Option<DetachedSignatureManifest> {
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }
    let untrusted_comment = lines[0].strip_prefix("untrusted comment:")?.trim();
    let signature_line = lines[1];
    if !is_plausible_base64_token(signature_line) {
        return None;
    }
    let (trusted_comment, global_signature) = match lines.len() {
        2 => (None, None),
        4 => {
            let trusted = lines[2].strip_prefix("trusted comment:")?.trim();
            let global = lines[3];
            if !is_plausible_base64_token(global) {
                return None;
            }
            (Some(trusted.to_owned()), Some(global.to_owned()))
        }
        _ => return None,
    };
    Some(DetachedSignatureManifest {
        untrusted_comment: untrusted_comment.to_owned(),
        signature_line: signature_line.to_owned(),
        trusted_comment,
        global_signature,
    })
}

fn is_plausible_base64_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() >= 16
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

fn log_signature_manifest_hook(tag: &str, signature_asset: Option<&DetachedSignatureAsset>) {
    match signature_asset {
        Some(sig) => {
            eprintln!(
                "[landdive::update] release {tag}: detected optional offline signature manifest '{}' \
                 (SHA-256 verification active; detached minisign verification hook reserved).",
                sig.name
            );
        }
        None => {
            eprintln!(
                "[landdive::update] release {tag}: no optional SHA256SUMS.minisig attached; \
                 proceeding with HTTPS + SHA-256 manifest verification."
            );
        }
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn format_wait(wait: Duration) -> String {
    let secs = wait.as_secs().max(1);
    if secs < 60 {
        format!("{secs} s")
    } else {
        format!("{} min", secs.div_ceil(60))
    }
}

/// Describe a failed HTTP response from GitHub (or a custom update server).
///
/// GitHub signals both its primary limit (`x-ratelimit-remaining: 0` plus
/// `x-ratelimit-reset`) and secondary limits (`retry-after`) with HTTP 403 or 429.
/// Those get an explicit "rate limit" message so they are never mistaken for an
/// unrelated authorization failure.
pub(crate) fn describe_http_failure(
    service: &str,
    status: reqwest::StatusCode,
    headers: &HeaderMap,
    auth: &ApiAuth,
    now: SystemTime,
) -> String {
    let code = status.as_u16();
    let remaining_exhausted = header_str(headers, "x-ratelimit-remaining") == Some("0");
    let retry_after = header_str(headers, "retry-after")
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs);
    let rate_limited =
        code == 429 || (code == 403 && (remaining_exhausted || retry_after.is_some()));
    if rate_limited {
        let wait = retry_after.or_else(|| {
            header_str(headers, "x-ratelimit-reset")
                .and_then(|v| v.parse::<u64>().ok())
                .and_then(|reset| {
                    (UNIX_EPOCH + Duration::from_secs(reset))
                        .duration_since(now)
                        .ok()
                })
        });
        let anonymous_quota = matches!(auth, ApiAuth::Anonymous) && remaining_exhausted;
        let mut msg = format!("{service} rate limit reached (HTTP {code})");
        if anonymous_quota {
            msg.push_str(
                "; anonymous GitHub API requests are limited to 60 per hour per IP address, \
                 which is shared on CGNAT, satellite, and VPN networks",
            );
        }
        match wait {
            Some(wait) => {
                let _ = write!(msg, "; try again in {}", format_wait(wait));
            }
            None => msg.push_str("; try again later"),
        }
        if anonymous_quota {
            msg.push_str(" or set GH_TOKEN/GITHUB_TOKEN to use your own GitHub quota");
        }
        return msg;
    }
    if let Some(token) = auth.token()
        && (code == 401 || code == 403)
    {
        return format!(
            "{service} rejected the token from {} (HTTP {code}); check or unset it",
            token.env_var
        );
    }
    format!("{service} returned HTTP {code}")
}

/// Latest release as reported by one of the metadata channels.
enum LatestRelease {
    /// Full metadata from the Releases API (or a compatible custom endpoint).
    Api(GithubRelease),
    /// Tag discovered from the `github.com/…/releases/latest` redirect.
    Web {
        tag: String,
        html_url: reqwest::Url,
        download_base: reqwest::Url,
    },
}

async fn fetch_latest_from_api(source: &ReleaseSource) -> Result<GithubRelease> {
    let parsed_url = validate_download_url(&source.api_url, source.allow_custom_origin)?;
    let client = build_http_client_with_redirects(METADATA_TIMEOUT, same_origin_redirect_policy())?;
    let mut request = client
        .get(parsed_url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(token) = source.auth.token() {
        request = request.header(reqwest::header::AUTHORIZATION, token.header.clone());
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("Contacting {}", source.api_label))?;
    let status = response.status();
    if !status.is_success() {
        bail!(
            "{}",
            describe_http_failure(
                &source.api_label,
                status,
                response.headers(),
                &source.auth,
                SystemTime::now(),
            )
        );
    }
    response
        .json()
        .await
        .with_context(|| format!("Parsing release metadata from {}", source.api_label))
}

/// Resolve a `…/releases/latest` redirect `location` into the release tag, its page,
/// and the `…/releases/download/<tag>/` base for assets.
pub(crate) fn parse_latest_release_redirect(
    request_url: &reqwest::Url,
    location: &str,
) -> Result<(String, reqwest::Url, reqwest::Url)> {
    let mut target = request_url
        .join(location)
        .with_context(|| format!("Invalid release redirect {location:?}"))?;
    ensure!(
        same_origin(request_url, &target),
        "Release page redirected off-origin to {}",
        target.host_str().unwrap_or("<no host>")
    );
    let repo_path = request_url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/releases/latest")
        .ok_or_else(|| anyhow!("Release page URL must end in /releases/latest: {request_url}"))?;
    let tag_prefix = format!("{repo_path}/releases/tag/");
    let path = target.path();
    let tag = path
        .get(..tag_prefix.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(&tag_prefix))
        .map(|_| &path[tag_prefix.len()..])
        .ok_or_else(|| {
            anyhow!("Release page redirected to {target} instead of a published release tag")
        })?;
    ensure!(
        !tag.is_empty()
            && !matches!(tag, "." | "..")
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')),
        "Release page redirected to an unexpected tag {tag:?}"
    );
    let tag = tag.to_owned();
    let download_base = request_url
        .join(&format!("{repo_path}/releases/download/{tag}/"))
        .context("Building release download URL")?;
    target.set_query(None);
    target.set_fragment(None);
    Ok((tag, target, download_base))
}

async fn fetch_latest_from_web(
    web_latest_url: &str,
    allow_custom_origin: bool,
) -> Result<LatestRelease> {
    let request_url = validate_download_url(web_latest_url, allow_custom_origin)?;
    let client =
        build_http_client_with_redirects(METADATA_TIMEOUT, reqwest::redirect::Policy::none())?;
    let response = client
        .get(request_url.clone())
        .send()
        .await
        .context("Contacting the GitHub release page")?;
    let status = response.status();
    if !status.is_redirection() {
        bail!(
            "{}",
            describe_http_failure(
                "GitHub release page",
                status,
                response.headers(),
                &ApiAuth::Unsupported,
                SystemTime::now(),
            )
        );
    }
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("GitHub release page redirect had no usable Location header"))?;
    let (tag, html_url, download_base) = parse_latest_release_redirect(&request_url, location)?;
    Ok(LatestRelease::Web {
        tag,
        html_url,
        download_base,
    })
}

enum ChecksumFetchOutcome {
    Found(String),
    NotFound,
}

async fn fetch_checksums_optional(
    url: &str,
    allow_custom_origin: bool,
) -> Result<ChecksumFetchOutcome> {
    let parsed = validate_download_url(url, allow_custom_origin)?;
    let response = build_http_client(METADATA_TIMEOUT)?
        .get(parsed)
        .send()
        .await
        .context("Downloading SHA256SUMS manifest")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(ChecksumFetchOutcome::NotFound);
    }
    ensure!(
        response.status().is_success(),
        "SHA256SUMS download returned HTTP {}",
        response.status().as_u16()
    );
    if let Some(len) = response.content_length() {
        ensure!(
            len <= MAX_CHECKSUMS_BYTES as u64,
            "SHA256SUMS exceeded maximum expected size"
        );
    }
    let bytes = response.bytes().await.context("Reading SHA256SUMS")?;
    ensure!(
        bytes.len() <= MAX_CHECKSUMS_BYTES,
        "SHA256SUMS exceeded maximum expected size"
    );
    let text = String::from_utf8(bytes.to_vec()).context("SHA256SUMS is not valid UTF-8")?;
    Ok(ChecksumFetchOutcome::Found(text))
}

/// Fetch and size-check a `SHA256SUMS` (or `SHA256SUMS.txt`) manifest. Never carries credentials.
async fn fetch_checksums(url: &str, allow_custom_origin: bool) -> Result<String> {
    match fetch_checksums_optional(url, allow_custom_origin).await? {
        ChecksumFetchOutcome::Found(text) => Ok(text),
        ChecksumFetchOutcome::NotFound => bail!("SHA256SUMS download returned HTTP 404"),
    }
}

/// Try `SHA256SUMS` first and fall back to `SHA256SUMS.txt` only on HTTP 404.
async fn fetch_web_checksums(
    download_base: &reqwest::Url,
    allow_custom_origin: bool,
) -> Option<(String, String)> {
    for candidate in CHECKSUM_ASSET_NAMES {
        let Ok(url) = download_base.join(candidate) else {
            continue;
        };
        let url_str = url.to_string();
        match fetch_checksums_optional(&url_str, allow_custom_origin).await {
            Ok(ChecksumFetchOutcome::Found(sums)) => return Some((url_str, sums)),
            Ok(ChecksumFetchOutcome::NotFound) => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Check GitHub Releases for a newer Landdive version.
///
/// Uses the Releases API first (with `GH_TOKEN`/`GITHUB_TOKEN` when set). If that
/// fails, e.g. because a shared IP exhausted the anonymous 60 requests/hour limit,
/// the default GitHub source falls back to the `github.com/…/releases/latest`
/// redirect plus the release's `SHA256SUMS` (or `SHA256SUMS.txt`), which are not
/// subject to that limit.
pub async fn check_for_update() -> Result<UpdateCheckOutcome> {
    let current = Version::current()?;
    let install_kind = InstallKind::detect();
    check_for_update_from_source(&ReleaseSource::from_env(), &current, &install_kind).await
}

/// Compatibility helper for checking updates against a single release API URL.
#[allow(dead_code)]
pub(crate) async fn check_for_update_from(
    api_url: &str,
    current: &Version,
    install_kind: &InstallKind,
    allow_custom_origin: bool,
) -> Result<UpdateCheckOutcome> {
    let source = if allow_custom_origin {
        ReleaseSource {
            api_url: api_url.to_owned(),
            api_label: custom_api_label(api_url),
            web_latest_url: None,
            allow_custom_origin: true,
            auth: ApiAuth::Unsupported,
        }
    } else {
        ReleaseSource {
            api_url: api_url.to_owned(),
            api_label: "GitHub API".to_owned(),
            web_latest_url: None,
            allow_custom_origin: false,
            auth: ApiAuth::Anonymous,
        }
    };
    check_for_update_from_source(&source, current, install_kind).await
}

pub(crate) async fn check_for_update_from_source(
    source: &ReleaseSource,
    current: &Version,
    install_kind: &InstallKind,
) -> Result<UpdateCheckOutcome> {
    let latest_release = match fetch_latest_from_api(source).await {
        Ok(release) => LatestRelease::Api(release),
        Err(api_err) => {
            let Some(web_latest_url) = source.web_latest_url.as_deref() else {
                return Err(api_err);
            };
            fetch_latest_from_web(web_latest_url, source.allow_custom_origin)
                .await
                .map_err(|web_err| {
                    anyhow!(
                        "{api_err:#}; the github.com release page fallback also failed: {web_err:#}"
                    )
                })?
        }
    };

    let up_to_date = |latest: Version| UpdateCheckOutcome::UpToDate {
        current: current.clone(),
        latest,
    };

    match latest_release {
        LatestRelease::Api(gh) => {
            if gh.draft || gh.prerelease {
                return Ok(up_to_date(current.clone()));
            }
            let latest = Version::parse(&gh.tag_name)
                .with_context(|| format!("Parsing release tag {:?}", gh.tag_name))?;
            if latest <= *current {
                return Ok(up_to_date(latest));
            }

            let expected_asset_name = install_kind.asset_name_for(&latest);
            let asset = expected_asset_name.as_deref().and_then(|wanted| {
                gh.assets
                    .iter()
                    .find(|a| a.name == wanted)
                    .map(|a| UpdateAsset {
                        name: a.name.clone(),
                        download_url: a.browser_download_url.clone(),
                        size: a.size,
                    })
            });
            let checksums_url =
                find_checksums_asset(&gh.assets).map(|a| a.browser_download_url.clone());
            let signature_asset = detect_signature_asset(&gh.assets);
            log_signature_manifest_hook(&gh.tag_name, signature_asset.as_ref());

            let html_url = if gh.html_url.trim().is_empty() {
                RELEASES_PAGE_URL.to_owned()
            } else {
                gh.html_url
            };
            let notes = gh.body.unwrap_or_default().trim().to_owned();

            Ok(UpdateCheckOutcome::Available {
                current: current.clone(),
                release: ReleaseInfo {
                    tag: gh.tag_name,
                    version: latest,
                    html_url,
                    notes,
                    checksums_url,
                    asset,
                },
                install_kind: install_kind.clone(),
            })
        }
        LatestRelease::Web {
            tag,
            html_url,
            download_base,
        } => {
            let latest =
                Version::parse(&tag).with_context(|| format!("Parsing release tag {tag:?}"))?;
            // `/releases/latest` never resolves to a prerelease; refuse one regardless.
            if latest.is_prerelease() {
                return Ok(up_to_date(current.clone()));
            }
            if latest <= *current {
                return Ok(up_to_date(latest));
            }

            // The redirect carries no asset list, so treat the release's SHA256SUMS
            // (or SHA256SUMS.txt on 404) as the manifest: only an installer it lists
            // is offered for automatic install. If it is missing or unreachable the
            // update is still reported, with the release page as the way to get it.
            let (checksums_url, asset) =
                match fetch_web_checksums(&download_base, source.allow_custom_origin).await {
                    Some((url, sums)) => {
                        let asset = install_kind
                            .asset_name_for(&latest)
                            .filter(|name| parse_sha256sums(&sums, name).is_some())
                            .and_then(|name| {
                                let download_url = download_base.join(&name).ok()?.to_string();
                                Some(UpdateAsset {
                                    name,
                                    download_url,
                                    size: None,
                                })
                            });
                        (Some(url), asset)
                    }
                    None => (None, None),
                };

            Ok(UpdateCheckOutcome::Available {
                current: current.clone(),
                release: ReleaseInfo {
                    tag,
                    version: latest,
                    html_url: html_url.to_string(),
                    notes: String::new(),
                    checksums_url,
                    asset,
                },
                install_kind: install_kind.clone(),
            })
        }
    }
}

/// Parse a `SHA256SUMS` (or `SHA256SUMS.txt`) manifest and return the lowercase 64-hex digest for `filename`.
pub fn parse_sha256sums(content: &str, filename: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let name = rest.strip_prefix('*').unwrap_or(rest).trim();
        let basename = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if (name == filename || basename == filename)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Directory used for staging verified update installers.
pub fn updates_staging_dir() -> Option<PathBuf> {
    default_state_dir().map(|dir| dir.join("updates"))
}

/// Remove old staged update files left over from prior updates.
pub fn cleanup_staged_updates() {
    if let Some(dir) = updates_staging_dir() {
        cleanup_staged_updates_in(&dir, CURRENT_VERSION, SystemTime::now());
    }
}

pub(crate) fn cleanup_staged_updates_in(dir: &Path, current_version: &str, now: SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let current = Version::parse(current_version).ok();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let is_temp = name_str.ends_with(".part") || name_str.ends_with(".tmp");
        let is_old = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_STAGED_AGE);
        let is_already_installed = current.as_ref().is_some_and(|cur| {
            extract_staged_version(&name_str).is_some_and(|staged| staged <= *cur)
        });
        if is_temp || is_old || is_already_installed {
            let _ = fs::remove_file(&path);
        }
    }
}

fn extract_staged_version(filename: &str) -> Option<Version> {
    let rest = filename
        .strip_prefix("Landdive-")
        .or_else(|| filename.strip_prefix("Freefall-"))?;
    let ver_str = rest
        .strip_suffix("-x86_64-setup.exe")
        .or_else(|| rest.strip_suffix("-x86_64.AppImage"))?;
    Version::parse(ver_str).ok()
}

/// Download and SHA-256-verify the release asset into the staging directory.
pub async fn download_and_verify_update<F>(release: &ReleaseInfo, on_progress: F) -> Result<PathBuf>
where
    F: FnMut(UpdateProgress),
{
    let dir = updates_staging_dir()
        .ok_or_else(|| anyhow!("Could not determine local state directory for Landdive updates"))?;
    let allow_custom_origin = ReleaseSource::from_env().allow_custom_origin;
    download_and_verify_into(release, &dir, allow_custom_origin, on_progress).await
}

pub(crate) async fn download_and_verify_into<F>(
    release: &ReleaseInfo,
    staging_dir: &Path,
    allow_custom_origin: bool,
    mut on_progress: F,
) -> Result<PathBuf>
where
    F: FnMut(UpdateProgress),
{
    let asset = release.asset.as_ref().ok_or_else(|| {
        anyhow!(
            "Landdive release {} has no installer asset for this platform",
            release.tag
        )
    })?;
    let checksums_url = release.checksums_url.as_deref().ok_or_else(|| {
        anyhow!(
            "Landdive release {} is missing SHA256SUMS; refusing unverified download",
            release.tag
        )
    })?;

    let asset_parsed = validate_download_url(&asset.download_url, allow_custom_origin)?;

    on_progress(UpdateProgress::FetchingChecksums);
    let checksums_text = fetch_checksums(checksums_url, allow_custom_origin).await?;
    let expected_sha256 = parse_sha256sums(&checksums_text, &asset.name).ok_or_else(|| {
        anyhow!(
            "SHA256SUMS for Landdive {} does not list {}",
            release.tag,
            asset.name
        )
    })?;

    fs::create_dir_all(staging_dir).with_context(|| {
        format!(
            "Creating update staging directory {}",
            staging_dir.display()
        )
    })?;

    let final_path = staging_dir.join(&asset.name);
    if final_path.is_file() && verify_file_sha256(&final_path, &expected_sha256).unwrap_or(false) {
        on_progress(UpdateProgress::Verifying);
        return Ok(final_path);
    }

    let part_path = staging_dir.join(format!("{}.{}.part", asset.name, std::process::id()));
    let result = stream_download_and_hash(
        asset_parsed,
        asset.size,
        &part_path,
        &expected_sha256,
        &mut on_progress,
    )
    .await;

    match result {
        Ok(()) => {
            if final_path.exists() {
                let _ = fs::remove_file(&final_path);
            }
            fs::rename(&part_path, &final_path)
                .with_context(|| format!("Moving verified update into {}", final_path.display()))?;
            Ok(final_path)
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            Err(err)
        }
    }
}

async fn stream_download_and_hash<F>(
    url: reqwest::Url,
    declared_size: Option<u64>,
    dest: &Path,
    expected_sha256: &str,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(UpdateProgress),
{
    let client = build_http_client(DOWNLOAD_TIMEOUT)?;
    let mut response = client
        .get(url)
        .send()
        .await
        .context("Downloading Landdive release installer")?;
    ensure!(
        response.status().is_success(),
        "Installer download returned HTTP {}",
        response.status().as_u16()
    );

    let total = response.content_length().or(declared_size);
    if let Some(len) = total {
        ensure!(
            len <= MAX_ASSET_BYTES,
            "Release installer size ({len} bytes) exceeds safety limit"
        );
    }

    let mut file =
        File::create(dest).with_context(|| format!("Creating staged file {}", dest.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now() - PROGRESS_EMIT_INTERVAL;

    on_progress(UpdateProgress::Downloading {
        downloaded: 0,
        total,
    });
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Reading release installer stream")?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        ensure!(
            downloaded <= MAX_ASSET_BYTES,
            "Release installer exceeded safety size limit during download"
        );
        file.write_all(&chunk)
            .with_context(|| format!("Writing staged file {}", dest.display()))?;
        hasher.update(&chunk);
        if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
            on_progress(UpdateProgress::Downloading { downloaded, total });
            last_emit = Instant::now();
        }
    }
    on_progress(UpdateProgress::Downloading { downloaded, total });
    file.flush()
        .with_context(|| format!("Flushing staged file {}", dest.display()))?;
    file.sync_all()
        .with_context(|| format!("Syncing staged file {}", dest.display()))?;
    drop(file);

    on_progress(UpdateProgress::Verifying);
    let actual_sha256 = hex_lower(&hasher.finalize());
    ensure!(
        actual_sha256 == expected_sha256,
        "SHA-256 verification failed (expected {expected_sha256}, got {actual_sha256})"
    );
    Ok(())
}

fn verify_file_sha256(path: &Path, expected_sha256: &str) -> Result<bool> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex_lower(&hasher.finalize()) == expected_sha256)
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Build the Inno Setup silent-upgrade arguments used by Landdive's Windows updater.
pub fn build_inno_setup_args(
    install_dir: &Path,
    per_machine: bool,
    current_pid: u32,
    restart_after_update: bool,
) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("/VERYSILENT"),
        OsString::from("/SUPPRESSMSGBOXES"),
        OsString::from("/NORESTART"),
        OsString::from("/SP-"),
        OsString::from("/CLOSEAPPLICATIONS"),
        OsString::from(if per_machine {
            "/ALLUSERS"
        } else {
            "/CURRENTUSER"
        }),
        OsString::from(format!("/DIR={}", install_dir.display())),
        OsString::from(format!("/WAITPID={current_pid}")),
    ];
    if restart_after_update {
        args.push(OsString::from("/RESTARTLANDDIVE=1"));
    }
    args
}

/// Apply a verified, staged update installer/image for the detected installation kind.
pub fn apply_staged_update(
    staged_path: &Path,
    install_kind: &InstallKind,
    restart_after_update: bool,
) -> Result<ApplyOutcome> {
    match install_kind {
        InstallKind::WindowsInstaller {
            install_dir,
            per_machine,
        } => {
            let args = build_inno_setup_args(
                install_dir,
                *per_machine,
                std::process::id(),
                restart_after_update,
            );
            Command::new(staged_path)
                .args(&args)
                .spawn()
                .with_context(|| {
                    format!(
                        "Launching Landdive Windows installer {}",
                        staged_path.display()
                    )
                })?;
            Ok(ApplyOutcome::ExitForInstaller)
        }
        InstallKind::WindowsPortable => {
            Command::new(staged_path).spawn().with_context(|| {
                format!(
                    "Launching Landdive Windows installer {}",
                    staged_path.display()
                )
            })?;
            Ok(ApplyOutcome::LaunchedInteractiveInstaller)
        }
        InstallKind::LinuxAppImage { path } => {
            replace_appimage_file(staged_path, path)?;
            if restart_after_update {
                let args: Vec<OsString> = env::args_os().skip(1).collect();
                Command::new(path)
                    .args(&args)
                    .spawn()
                    .with_context(|| {
                        format!("Relaunching updated Landdive AppImage {}", path.display())
                    })?;
            }
            Ok(ApplyOutcome::ExitForInstaller)
        }
        InstallKind::WindowsScoop | InstallKind::PackageManaged { .. } => {
            bail!(
                "Automatic installation is not supported for this install type; {}",
                install_kind
                    .management_hint()
                    .unwrap_or("download the latest Landdive release from GitHub Releases")
            )
        }
    }
}

pub(crate) fn replace_appimage_file(staged_path: &Path, target_path: &Path) -> Result<()> {
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "AppImage path has no parent directory: {}",
                target_path.display()
            )
        })?;
    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Landdive.AppImage");
    let temp_target = parent.join(format!(".{file_name}.update.{}", std::process::id()));

    fs::copy(staged_path, &temp_target)
        .with_context(|| format!("Copying verified AppImage into {}", temp_target.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&temp_target, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&temp_target);
            return Err(err)
                .with_context(|| format!("Marking {} executable", temp_target.display()));
        }
    }

    if let Err(err) = fs::rename(&temp_target, target_path) {
        let _ = fs::remove_file(&temp_target);
        return Err(err)
            .with_context(|| format!("Replacing AppImage at {}", target_path.display()));
    }
    let _ = fs::remove_file(staged_path);
    Ok(())
}

/// CLI handler for `landdive --check-update`.
pub async fn run_cli_check_update() -> Result<()> {
    match check_for_update().await? {
        UpdateCheckOutcome::UpToDate { current, latest } => {
            println!("Landdive v{current} is up to date (latest: v{latest}).");
        }
        UpdateCheckOutcome::Available {
            current,
            release,
            install_kind,
        } => {
            println!(
                "Update available: Landdive v{current} -> {} ({})",
                release.tag, release.html_url
            );
            if install_kind.can_self_update() && release.has_verifiable_asset() {
                println!("Run `landdive --update` to download, verify, and install it.");
            } else if let Some(hint) = install_kind.management_hint() {
                println!("{hint}");
            }
        }
    }
    Ok(())
}

/// CLI handler for `landdive --update`.
pub async fn run_cli_update() -> Result<()> {
    cleanup_staged_updates();
    match check_for_update().await? {
        UpdateCheckOutcome::UpToDate { current, latest } => {
            println!("Landdive v{current} is already up to date (latest: v{latest}).");
            Ok(())
        }
        UpdateCheckOutcome::Available {
            current,
            release,
            install_kind,
        } => {
            println!("Updating Landdive from v{current} to {}…", release.tag);
            if !install_kind.can_self_update() {
                if let Some(hint) = install_kind.management_hint() {
                    println!("{hint}");
                }
                println!("Release page: {}", release.html_url);
                return Ok(());
            }
            let mut last_percent: Option<u64> = None;
            let staged = download_and_verify_update(&release, |progress| match progress {
                UpdateProgress::FetchingChecksums => {
                    println!("Fetching SHA256SUMS…");
                }
                UpdateProgress::Downloading { downloaded, total } => {
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let pct = downloaded.saturating_mul(100) / total;
                        if last_percent != Some(pct) && (pct % 10 == 0 || pct == 100) {
                            println!("Downloading… {pct}% ({downloaded}/{total} bytes)");
                            last_percent = Some(pct);
                        }
                    }
                }
                UpdateProgress::Verifying => {
                    println!("Verifying SHA-256 checksum…");
                }
                UpdateProgress::Launching => {}
            })
            .await?;
            println!("Verified {}. Launching installer…", staged.display());
            match apply_staged_update(&staged, &install_kind, false)? {
                ApplyOutcome::ExitForInstaller => {
                    println!(
                        "Update to {} started in the background. Landdive will exit to finish installing.",
                        release.tag
                    );
                }
                ApplyOutcome::LaunchedInteractiveInstaller => {
                    println!(
                        "Launched the Landdive {} Windows installer. Complete the wizard to finish installing.",
                        release.tag
                    );
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    fn custom_source(api_url: String) -> ReleaseSource {
        ReleaseSource {
            api_url,
            api_label: "Update server".to_owned(),
            web_latest_url: None,
            allow_custom_origin: true,
            auth: ApiAuth::Unsupported,
        }
    }

    fn lookup_from<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn test_token(secret: &str) -> GithubToken {
        GithubToken::from_lookup(&lookup_from(&[("GH_TOKEN", secret)])).expect("valid test token")
    }

    fn headers(pairs: &[(&'static str, String)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).expect("header value"));
        }
        map
    }

    /// One canned HTTP response for the scripted mock server.
    struct Canned {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
    }

    impl Canned {
        fn ok(body: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: body.into(),
            }
        }

        fn status(status: u16, headers: Vec<(&'static str, String)>) -> Self {
            Self {
                status,
                headers,
                body: br#"{"message":"canned"}"#.to_vec(),
            }
        }

        fn redirect(status: u16, location: impl Into<String>) -> Self {
            Self::status(status, vec![("location", location.into())])
        }
    }

    /// (path, Authorization header) for every request the mock server received.
    type Hits = Arc<Mutex<Vec<(String, Option<String>)>>>;

    async fn bind_loopback() -> Result<(TcpListener, String)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        Ok((listener, base))
    }

    /// Serve `routes` (unknown paths return 404) and record every request.
    fn serve_scripted(
        listener: TcpListener,
        routes: HashMap<String, Canned>,
    ) -> (Hits, tokio::task::JoinHandle<()>) {
        let hits: Hits = Arc::default();
        let routes = Arc::new(routes);
        let recorded = hits.clone();
        let app = Router::new().fallback(move |req: axum::extract::Request| {
            let routes = routes.clone();
            let recorded = recorded.clone();
            async move {
                let path = req.uri().path().to_owned();
                let auth = req
                    .headers()
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                recorded
                    .lock()
                    .expect("hits lock")
                    .push((path.clone(), auth));
                let mut builder = axum::http::Response::builder();
                let body = match routes.get(&path) {
                    Some(canned) => {
                        builder = builder.status(canned.status);
                        for (name, value) in &canned.headers {
                            builder = builder.header(*name, value.as_str());
                        }
                        canned.body.clone()
                    }
                    None => {
                        builder = builder.status(404);
                        b"not found".to_vec()
                    }
                };
                builder
                    .body(axum::body::Body::from(body))
                    .expect("canned response")
            }
        });
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (hits, server)
    }

    fn hits_for(hits: &Hits, path: &str) -> Vec<Option<String>> {
        hits.lock()
            .expect("hits lock")
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, auth)| auth.clone())
            .collect()
    }

    fn rate_limited_headers(reset_in: Duration) -> Vec<(&'static str, String)> {
        let reset = (SystemTime::now() + reset_in)
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs();
        vec![
            ("x-ratelimit-limit", "60".to_owned()),
            ("x-ratelimit-remaining", "0".to_owned()),
            ("x-ratelimit-reset", reset.to_string()),
        ]
    }

    #[test]
    fn rate_limit_responses_get_a_distinct_actionable_message() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let primary = headers(&[
            ("x-ratelimit-remaining", "0".to_owned()),
            (
                "x-ratelimit-reset",
                (1_700_000_000u64 + 14 * 60 + 5).to_string(),
            ),
        ]);
        let forbidden = reqwest::StatusCode::FORBIDDEN;

        let anon =
            describe_http_failure("GitHub API", forbidden, &primary, &ApiAuth::Anonymous, now);
        assert!(
            anon.starts_with("GitHub API rate limit reached (HTTP 403)"),
            "{anon}"
        );
        assert!(anon.contains("60 per hour per IP address"), "{anon}");
        assert!(anon.contains("try again in 15 min"), "{anon}");
        assert!(anon.contains("set GH_TOKEN/GITHUB_TOKEN"), "{anon}");
        assert!(!anon.contains("returned HTTP 403"), "{anon}");

        let token = ApiAuth::Token(test_token("secret-token"));
        let authed = describe_http_failure("GitHub API", forbidden, &primary, &token, now);
        assert!(
            authed.starts_with("GitHub API rate limit reached (HTTP 403)"),
            "{authed}"
        );
        assert!(!authed.contains("60 per hour"), "{authed}");
        assert!(!authed.contains("set GH_TOKEN"), "{authed}");
        assert!(!authed.contains("secret-token"), "{authed}");

        // Secondary rate limits carry Retry-After instead of an exhausted quota.
        let secondary = headers(&[("retry-after", "90".to_owned())]);
        let msg = describe_http_failure(
            "GitHub API",
            forbidden,
            &secondary,
            &ApiAuth::Anonymous,
            now,
        );
        assert_eq!(
            msg,
            "GitHub API rate limit reached (HTTP 403); try again in 2 min"
        );

        let msg = describe_http_failure(
            "GitHub release page",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &HeaderMap::new(),
            &ApiAuth::Unsupported,
            now,
        );
        assert_eq!(
            msg,
            "GitHub release page rate limit reached (HTTP 429); try again later"
        );

        let short = headers(&[("retry-after", "30".to_owned())]);
        let msg = describe_http_failure(
            "GitHub API",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &short,
            &ApiAuth::Anonymous,
            now,
        );
        assert!(msg.ends_with("try again in 30 s"), "{msg}");

        let zero_wait = headers(&[("retry-after", "0".to_owned())]);
        let msg = describe_http_failure(
            "GitHub API",
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &zero_wait,
            &ApiAuth::Anonymous,
            now,
        );
        assert!(msg.ends_with("try again in 1 s"), "{msg}");

        // A reset time already in the past (clock skew) must not produce a bogus wait.
        let stale = headers(&[
            ("x-ratelimit-remaining", "0".to_owned()),
            ("x-ratelimit-reset", "1".to_owned()),
        ]);
        let msg = describe_http_failure("GitHub API", forbidden, &stale, &token, now);
        assert_eq!(
            msg,
            "GitHub API rate limit reached (HTTP 403); try again later"
        );

        // A plain 403 without rate-limit headers is not misreported as a rate limit.
        let msg = describe_http_failure(
            "GitHub API",
            forbidden,
            &HeaderMap::new(),
            &ApiAuth::Anonymous,
            now,
        );
        assert_eq!(msg, "GitHub API returned HTTP 403");
        let remaining = headers(&[("x-ratelimit-remaining", "12".to_owned())]);
        let msg = describe_http_failure(
            "GitHub API",
            forbidden,
            &remaining,
            &ApiAuth::Anonymous,
            now,
        );
        assert_eq!(msg, "GitHub API returned HTTP 403");

        // A rejected credential names the variable it came from, never its value.
        let msg = describe_http_failure(
            "GitHub API",
            reqwest::StatusCode::UNAUTHORIZED,
            &HeaderMap::new(),
            &token,
            now,
        );
        assert_eq!(
            msg,
            "GitHub API rejected the token from GH_TOKEN (HTTP 401); check or unset it"
        );

        let msg = describe_http_failure(
            "GitHub API",
            reqwest::StatusCode::BAD_GATEWAY,
            &HeaderMap::new(),
            &token,
            now,
        );
        assert_eq!(msg, "GitHub API returned HTTP 502");

        // Custom update servers never get GitHub token or quota advice.
        let msg = describe_http_failure(
            "Update server mirror.example.com",
            forbidden,
            &primary,
            &ApiAuth::Unsupported,
            now,
        );
        assert_eq!(
            msg,
            "Update server mirror.example.com rate limit reached (HTTP 403); try again in 15 min"
        );
    }

    #[test]
    fn github_token_env_lookup_follows_gh_precedence_and_rejects_malformed_values() {
        let token = GithubToken::from_lookup(&lookup_from(&[
            ("GITHUB_TOKEN", "second"),
            ("GH_TOKEN", "  first\n"),
        ]))
        .expect("token");
        assert_eq!(token.env_var, "GH_TOKEN");
        assert_eq!(token.header.to_str().ok(), Some("Bearer first"));
        assert!(token.header.is_sensitive());
        let debug = format!("{token:?}");
        assert!(!debug.contains("first"), "{debug}");
        assert!(debug.contains("GH_TOKEN"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");

        for bad in [
            "",
            "   ",
            "two words",
            "line\nbreak",
            "line\rbreak",
            "tab\tinside",
            "ctrl\x00char",
            "caf\u{e9}",
        ] {
            let token = GithubToken::from_lookup(&lookup_from(&[
                ("GH_TOKEN", bad),
                ("GITHUB_TOKEN", "fallback"),
            ]))
            .expect("falls back to GITHUB_TOKEN");
            assert_eq!(token.env_var, "GITHUB_TOKEN", "GH_TOKEN={bad:?}");
            assert_eq!(token.header.to_str().ok(), Some("Bearer fallback"));
        }

        assert!(GithubToken::from_lookup(&lookup_from(&[])).is_none());
        assert!(GithubToken::from_lookup(&lookup_from(&[("GITHUB_TOKEN", " \n")])).is_none());
    }

    #[test]
    fn release_source_only_uses_tokens_and_fallback_for_github() {
        let default = ReleaseSource::from_lookup(&lookup_from(&[("GH_TOKEN", "secret")]));
        assert_eq!(default.api_url, DEFAULT_RELEASE_API_URL);
        assert_eq!(default.web_latest_url.as_deref(), Some(RELEASES_PAGE_URL));
        assert!(!default.allow_custom_origin);
        assert!(matches!(default.auth, ApiAuth::Token(_)));

        let anonymous = ReleaseSource::from_lookup(&lookup_from(&[]));
        assert!(matches!(anonymous.auth, ApiAuth::Anonymous));
        assert!(anonymous.web_latest_url.is_some());

        let custom = ReleaseSource::from_lookup(&lookup_from(&[
            (ENV_UPDATE_URL, " https://mirror.landdive.ai/latest.json "),
            (LEGACY_ENV_UPDATE_URL, "https://legacy.example.com/latest"),
            ("GH_TOKEN", "secret"),
            ("GITHUB_TOKEN", "secret"),
        ]));
        assert_eq!(custom.api_url, "https://mirror.landdive.ai/latest.json");
        assert_eq!(custom.api_label, "Update server mirror.landdive.ai");
        assert!(custom.allow_custom_origin);
        assert!(
            matches!(custom.auth, ApiAuth::Unsupported),
            "custom origins must never get GitHub tokens"
        );
        assert!(
            custom.web_latest_url.is_none(),
            "custom origins must not fall back to github.com"
        );

        let legacy_custom = ReleaseSource::from_lookup(&lookup_from(&[
            (
                LEGACY_ENV_UPDATE_URL,
                " https://mirror.example.com/latest.json ",
            ),
            ("GH_TOKEN", "secret"),
        ]));
        assert_eq!(
            legacy_custom.api_url,
            "https://mirror.example.com/latest.json"
        );
        assert_eq!(legacy_custom.api_label, "Update server mirror.example.com");
        assert!(legacy_custom.allow_custom_origin);
        assert!(matches!(legacy_custom.auth, ApiAuth::Unsupported));
        assert!(legacy_custom.web_latest_url.is_none());

        let blank = ReleaseSource::from_lookup(&lookup_from(&[(ENV_UPDATE_URL, "  ")]));
        assert_eq!(blank.api_url, DEFAULT_RELEASE_API_URL);
    }

    #[test]
    fn latest_release_redirect_parsing_is_strict() -> Result<()> {
        let request = reqwest::Url::parse(RELEASES_PAGE_URL)?;

        let (tag, html, base) = parse_latest_release_redirect(
            &request,
            "https://github.com/JonePoon/landdive/releases/tag/v0.16.0",
        )?;
        assert_eq!(tag, "v0.16.0");
        assert_eq!(
            html.as_str(),
            "https://github.com/JonePoon/landdive/releases/tag/v0.16.0"
        );
        assert_eq!(
            base.join("SHA256SUMS")?.as_str(),
            "https://github.com/JonePoon/landdive/releases/download/v0.16.0/SHA256SUMS"
        );

        let (tag, html, base) = parse_latest_release_redirect(
            &request,
            "/jonepoon/Landdive/releases/tag/v0.17.0?ref=bar#top",
        )?;
        assert_eq!(tag, "v0.17.0");
        assert_eq!(
            html.as_str(),
            "https://github.com/jonepoon/Landdive/releases/tag/v0.17.0"
        );
        assert_eq!(
            base.as_str(),
            "https://github.com/JonePoon/landdive/releases/download/v0.17.0/"
        );

        for bad in [
            "https://evil.example.com/JonePoon/landdive/releases/tag/v9.9.9",
            "http://github.com/JonePoon/landdive/releases/tag/v9.9.9",
            "https://github.com:8443/JonePoon/landdive/releases/tag/v9.9.9",
            "https://github.com/JonePoon/landdive/releases",
            "https://github.com/someone/else/releases/tag/v9.9.9",
            "/JonePoon/landdive/releases/tag/",
            "/JonePoon/landdive/releases/tag/.",
            "/JonePoon/landdive/releases/tag/..",
            "/JonePoon/landdive/releases/tag/v1.0.0%2F..%2Fevil",
            "/JonePoon/landdive/releases/tag/v1.0.0/extra",
        ] {
            assert!(
                parse_latest_release_redirect(&request, bad).is_err(),
                "accepted {bad}"
            );
        }

        let not_latest = reqwest::Url::parse("https://github.com/JonePoon/landdive/releases")?;
        assert!(parse_latest_release_redirect(&not_latest, "/x/releases/tag/v1.0.0").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn rate_limited_api_falls_back_to_release_redirect_without_leaking_token() -> Result<()> {
        let payload = b"fake-appimage-payload-0.17.0".to_vec();
        let asset_name = "Landdive-0.17.0-x86_64.AppImage";
        let sums = format!(
            "{}  {asset_name}\n{}  Landdive-0.17.0-x86_64-setup.exe\n",
            hex_lower(&Sha256::digest(&payload)),
            "1".repeat(64)
        );
        let (listener, base) = bind_loopback().await?;
        let routes = HashMap::from([
            (
                "/api/latest".to_owned(),
                Canned::status(403, rate_limited_headers(Duration::from_secs(600))),
            ),
            (
                "/o/r/releases/latest".to_owned(),
                Canned::redirect(302, format!("{base}/o/r/releases/tag/v0.17.0")),
            ),
            (
                "/o/r/releases/download/v0.17.0/SHA256SUMS".to_owned(),
                Canned::ok(sums),
            ),
            (
                format!("/o/r/releases/download/v0.17.0/{asset_name}"),
                Canned::ok(payload.clone()),
            ),
        ]);
        let (hits, server) = serve_scripted(listener, routes);

        let source = ReleaseSource {
            api_url: format!("{base}/api/latest"),
            api_label: "GitHub API".to_owned(),
            web_latest_url: Some(format!("{base}/o/r/releases/latest")),
            allow_custom_origin: true,
            auth: ApiAuth::Token(test_token("secret-token")),
        };
        let kind = InstallKind::LinuxAppImage {
            path: PathBuf::from("/home/test/Applications/Landdive.AppImage"),
        };
        let outcome =
            check_for_update_from_source(&source, &Version::parse("0.16.0")?, &kind).await?;
        let release = match outcome {
            UpdateCheckOutcome::Available { release, .. } => release,
            other => panic!("expected Available, got {other:?}"),
        };
        assert_eq!(release.tag, "v0.17.0");
        assert_eq!(release.version, Version::parse("0.17.0")?);
        assert_eq!(release.html_url, format!("{base}/o/r/releases/tag/v0.17.0"));
        assert_eq!(
            release.checksums_url.as_deref(),
            Some(format!("{base}/o/r/releases/download/v0.17.0/SHA256SUMS").as_str())
        );
        let asset = release.asset.clone().expect("asset listed in SHA256SUMS");
        assert_eq!(asset.name, asset_name);
        assert_eq!(
            asset.download_url,
            format!("{base}/o/r/releases/download/v0.17.0/{asset_name}")
        );
        assert!(release.has_verifiable_asset());

        let staging = tempfile::tempdir()?;
        let staged = download_and_verify_into(&release, staging.path(), true, |_| {}).await?;
        assert_eq!(fs::read(&staged)?, payload);

        // The token went to the API request only, never to github.com pages or downloads.
        assert_eq!(
            hits_for(&hits, "/api/latest"),
            vec![Some("Bearer secret-token".to_owned())]
        );
        let leaked: Vec<_> = hits
            .lock()
            .expect("hits lock")
            .iter()
            .filter(|(path, auth)| path != "/api/latest" && auth.is_some())
            .cloned()
            .collect();
        assert!(leaked.is_empty(), "token leaked to {leaked:?}");
        assert_eq!(hits_for(&hits, "/o/r/releases/latest").len(), 1);
        assert!(hits_for(&hits, "/o/r/releases/download/v0.17.0/SHA256SUMS.txt").is_empty());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn web_fallback_retries_sha256sums_txt_on_404() -> Result<()> {
        let payload = b"fake-windows-setup-payload-0.17.0".to_vec();
        let asset_name = "Landdive-0.17.0-x86_64-setup.exe";
        let sums = format!("{}  {asset_name}\n", hex_lower(&Sha256::digest(&payload)));
        let (listener, base) = bind_loopback().await?;
        let routes = HashMap::from([
            (
                "/api/latest".to_owned(),
                Canned::status(403, rate_limited_headers(Duration::from_secs(600))),
            ),
            (
                "/o/r/releases/latest".to_owned(),
                Canned::redirect(302, "/o/r/releases/tag/v0.17.0"),
            ),
            (
                "/o/r/releases/download/v0.17.0/SHA256SUMS.txt".to_owned(),
                Canned::ok(sums),
            ),
            (
                format!("/o/r/releases/download/v0.17.0/{asset_name}"),
                Canned::ok(payload.clone()),
            ),
        ]);
        let (hits, server) = serve_scripted(listener, routes);

        let source = ReleaseSource {
            api_url: format!("{base}/api/latest"),
            api_label: "GitHub API".to_owned(),
            web_latest_url: Some(format!("{base}/o/r/releases/latest")),
            allow_custom_origin: true,
            auth: ApiAuth::Token(test_token("secret-token")),
        };
        let kind = InstallKind::WindowsInstaller {
            install_dir: PathBuf::from(r"C:\Users\test\AppData\Local\Programs\Landdive"),
            per_machine: false,
        };
        let outcome =
            check_for_update_from_source(&source, &Version::parse("0.16.0")?, &kind).await?;
        let release = match outcome {
            UpdateCheckOutcome::Available { release, .. } => release,
            other => panic!("expected Available, got {other:?}"),
        };
        assert_eq!(
            release.checksums_url.as_deref(),
            Some(format!("{base}/o/r/releases/download/v0.17.0/SHA256SUMS.txt").as_str())
        );
        assert_eq!(
            release.asset.as_ref().map(|a| a.name.as_str()),
            Some(asset_name)
        );
        assert!(release.has_verifiable_asset());

        let staging = tempfile::tempdir()?;
        let staged = download_and_verify_into(&release, staging.path(), true, |_| {}).await?;
        assert_eq!(fs::read(&staged)?, payload);

        assert_eq!(
            hits_for(&hits, "/o/r/releases/download/v0.17.0/SHA256SUMS").len(),
            1
        );
        assert_eq!(
            hits_for(&hits, "/o/r/releases/download/v0.17.0/SHA256SUMS.txt").len(),
            2
        );
        let leaked: Vec<_> = hits
            .lock()
            .expect("hits lock")
            .iter()
            .filter(|(path, auth)| path != "/api/latest" && auth.is_some())
            .cloned()
            .collect();
        assert!(leaked.is_empty(), "token leaked to {leaked:?}");

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn api_redirects_stay_on_origin_and_never_forward_the_token() -> Result<()> {
        let release_json = json!({
            "tag_name": "v0.17.0",
            "html_url": "https://github.com/JonePoon/landdive/releases/tag/v0.17.0",
            "assets": [],
        })
        .to_string();

        let (other_listener, other_base) = bind_loopback().await?;
        let (other_hits, other_server) = serve_scripted(
            other_listener,
            HashMap::from([("/stolen".to_owned(), Canned::ok(release_json.clone()))]),
        );

        let (listener, base) = bind_loopback().await?;
        let (hits, server) = serve_scripted(
            listener,
            HashMap::from([
                (
                    "/api/offsite".to_owned(),
                    Canned::redirect(302, format!("{other_base}/stolen")),
                ),
                (
                    "/api/moved".to_owned(),
                    Canned::redirect(301, "/api/latest"),
                ),
                ("/api/latest".to_owned(), Canned::ok(release_json)),
            ]),
        );
        let kind = InstallKind::PackageManaged {
            hint: "test".to_owned(),
        };
        let current = Version::parse("0.16.0")?;

        let mut offsite = custom_source(format!("{base}/api/offsite"));
        offsite.auth = ApiAuth::Token(test_token("secret-token"));
        let err = check_for_update_from_source(&offsite, &current, &kind)
            .await
            .expect_err("cross-origin redirect must not be followed");
        assert!(err.to_string().contains("returned HTTP 302"), "{err:#}");
        assert!(
            other_hits.lock().expect("hits lock").is_empty(),
            "metadata request reached another origin"
        );

        let mut moved = custom_source(format!("{base}/api/moved"));
        moved.auth = ApiAuth::Token(test_token("secret-token"));
        let outcome = check_for_update_from_source(&moved, &current, &kind).await?;
        assert!(matches!(outcome, UpdateCheckOutcome::Available { .. }));
        assert_eq!(
            hits_for(&hits, "/api/latest"),
            vec![Some("Bearer secret-token".to_owned())]
        );

        server.abort();
        other_server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn custom_origin_rate_limit_is_reported_without_github_fallback() -> Result<()> {
        let (listener, base) = bind_loopback().await?;
        let (hits, server) = serve_scripted(
            listener,
            HashMap::from([(
                "/latest".to_owned(),
                Canned::status(429, vec![("retry-after", "30".to_owned())]),
            )]),
        );
        let err = check_for_update_from_source(
            &custom_source(format!("{base}/latest")),
            &Version::parse("0.16.0")?,
            &InstallKind::WindowsPortable,
        )
        .await
        .expect_err("rate limited");
        assert_eq!(
            err.to_string(),
            "Update server rate limit reached (HTTP 429); try again in 30 s"
        );
        assert_eq!(hits.lock().expect("hits lock").len(), 1);
        assert_eq!(hits_for(&hits, "/latest"), vec![None]);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn web_fallback_degrades_gracefully() -> Result<()> {
        let (listener, base) = bind_loopback().await?;
        let (hits, server) = serve_scripted(
            listener,
            HashMap::from([
                ("/api/latest".to_owned(), Canned::status(500, Vec::new())),
                (
                    "/o/r/releases/latest".to_owned(),
                    Canned::redirect(302, "/o/r/releases/tag/v0.17.0"),
                ),
                (
                    "/err/r/releases/latest".to_owned(),
                    Canned::redirect(302, "/err/r/releases/tag/v0.17.0"),
                ),
                (
                    "/err/r/releases/download/v0.17.0/SHA256SUMS".to_owned(),
                    Canned::status(500, Vec::new()),
                ),
                (
                    "/partial/r/releases/latest".to_owned(),
                    Canned::redirect(302, "/partial/r/releases/tag/v0.17.0"),
                ),
                (
                    "/partial/r/releases/download/v0.17.0/SHA256SUMS".to_owned(),
                    Canned::ok(format!("{}  Landdive-0.17.0-x86_64.AppImage\n", "a".repeat(64))),
                ),
                (
                    "/pre/r/releases/latest".to_owned(),
                    Canned::redirect(302, "/pre/r/releases/tag/v0.18.0-rc.1"),
                ),
                (
                    "/api/limited".to_owned(),
                    Canned::status(403, rate_limited_headers(Duration::from_secs(60))),
                ),
                (
                    "/blocked/releases/latest".to_owned(),
                    Canned::status(429, Vec::new()),
                ),
            ]),
        );
        let source = |api: &str, web: &str| ReleaseSource {
            api_url: format!("{base}{api}"),
            api_label: "GitHub API".to_owned(),
            web_latest_url: Some(format!("{base}{web}")),
            allow_custom_origin: true,
            auth: ApiAuth::Anonymous,
        };
        let kind = InstallKind::LinuxAppImage {
            path: PathBuf::from("/home/test/Landdive.AppImage"),
        };

        // Missing SHA256SUMS and SHA256SUMS.txt still reports the update, but never offers an unverified install.
        let outcome = check_for_update_from_source(
            &source("/api/latest", "/o/r/releases/latest"),
            &Version::parse("0.16.0")?,
            &kind,
        )
        .await?;
        let release = match outcome {
            UpdateCheckOutcome::Available { release, .. } => release,
            other => panic!("expected Available, got {other:?}"),
        };
        assert_eq!(release.html_url, format!("{base}/o/r/releases/tag/v0.17.0"));
        assert!(release.asset.is_none());
        assert!(release.checksums_url.is_none());
        assert!(!release.has_verifiable_asset());
        assert_eq!(
            hits_for(&hits, "/o/r/releases/download/v0.17.0/SHA256SUMS").len(),
            1
        );
        assert_eq!(
            hits_for(&hits, "/o/r/releases/download/v0.17.0/SHA256SUMS.txt").len(),
            1
        );

        // Non-404 checksums failure stops immediately without retrying SHA256SUMS.txt.
        let outcome = check_for_update_from_source(
            &source("/api/latest", "/err/r/releases/latest"),
            &Version::parse("0.16.0")?,
            &kind,
        )
        .await?;
        let release = match outcome {
            UpdateCheckOutcome::Available { release, .. } => release,
            other => panic!("expected Available, got {other:?}"),
        };
        assert!(release.asset.is_none());
        assert!(release.checksums_url.is_none());
        assert_eq!(
            hits_for(&hits, "/err/r/releases/download/v0.17.0/SHA256SUMS").len(),
            1
        );
        assert!(hits_for(&hits, "/err/r/releases/download/v0.17.0/SHA256SUMS.txt").is_empty());

        // Checksums present but missing this platform's installer degrades to asset: None.
        let outcome = check_for_update_from_source(
            &source("/api/latest", "/partial/r/releases/latest"),
            &Version::parse("0.16.0")?,
            &InstallKind::WindowsPortable,
        )
        .await?;
        let release = match outcome {
            UpdateCheckOutcome::Available { release, .. } => release,
            other => panic!("expected Available, got {other:?}"),
        };
        assert!(release.asset.is_none());
        assert!(!release.has_verifiable_asset());

        // Prerelease tag on /releases/latest is refused as UpToDate without fetching checksums.
        let outcome = check_for_update_from_source(
            &source("/api/latest", "/pre/r/releases/latest"),
            &Version::parse("0.16.0")?,
            &kind,
        )
        .await?;
        assert!(matches!(outcome, UpdateCheckOutcome::UpToDate { .. }));
        assert!(hits_for(&hits, "/pre/r/releases/download/v0.18.0-rc.1/SHA256SUMS").is_empty());

        // Already current: no SHA256SUMS request at all.
        let outcome = check_for_update_from_source(
            &source("/api/latest", "/o/r/releases/latest"),
            &Version::parse("0.17.0")?,
            &kind,
        )
        .await?;
        assert!(matches!(outcome, UpdateCheckOutcome::UpToDate { .. }));
        assert_eq!(
            hits_for(&hits, "/o/r/releases/download/v0.17.0/SHA256SUMS").len(),
            1
        );

        // Both channels failing explains both, leading with the API rate limit.
        let err = check_for_update_from_source(
            &source("/api/limited", "/blocked/releases/latest"),
            &Version::parse("0.16.0")?,
            &kind,
        )
        .await
        .expect_err("both channels fail");
        let msg = err.to_string();
        assert!(
            msg.starts_with("GitHub API rate limit reached (HTTP 403)"),
            "{msg}"
        );
        assert!(
            msg.contains(
                "the github.com release page fallback also failed: \
                 GitHub release page rate limit reached (HTTP 429)"
            ),
            "{msg}"
        );

        server.abort();
        Ok(())
    }

    #[test]
    fn semver_parsing_and_ordering() -> Result<()> {
        let v1 = Version::parse("v0.13.1")?;
        let v2 = Version::parse("0.14.0")?;
        let v2_rc1 = Version::parse("v0.14.0-rc.1")?;
        let v2_rc2 = Version::parse("v0.14.0-rc.2")?;
        let v2_rc10 = Version::parse("v0.14.0-rc.10")?;

        assert!(v1 < v2_rc1);
        assert!(v2_rc1 < v2_rc2);
        assert!(v2_rc2 < v2_rc10);
        assert!(v2_rc10 < v2);
        assert_eq!(v1.to_string(), "0.13.1");
        assert_eq!(v2_rc1.to_string(), "0.14.0-rc.1");

        assert!(Version::parse("not-a-version").is_err());
        assert!(Version::parse("1.2").is_err());
        assert!(Version::parse("1.2.3-").is_err());
        assert!(Version::parse("1.2.3.4").is_err());
        Ok(())
    }

    #[test]
    fn sha256sums_parser_handles_standard_formats_and_rejects_bad_hashes() {
        let good_hash = "8cc1b7efdec66fc81a674dedd399da9afeb29be5266418d53c20c82000b0733b";
        let content = format!(
            "\
# comment
{good_hash}  Landdive-0.14.0-x86_64-setup.exe
ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789 *dist/Landdive-0.14.0-x86_64.AppImage
short  bad.exe
zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz  nonhex.exe
"
        );
        assert_eq!(
            parse_sha256sums(&content, "Landdive-0.14.0-x86_64-setup.exe").as_deref(),
            Some(good_hash)
        );
        assert_eq!(
            parse_sha256sums(&content, "Landdive-0.14.0-x86_64.AppImage").as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(parse_sha256sums(&content, "bad.exe"), None);
        assert_eq!(parse_sha256sums(&content, "nonhex.exe"), None);
        assert_eq!(parse_sha256sums(&content, "missing.exe"), None);
    }

    #[test]
    fn minisig_manifest_parser_handles_valid_and_invalid_payloads() {
        let full = "\
untrusted comment: signature from landdive release key
RWR1234567890abcdef+/==
trusted comment: timestamp:1766284800\tfile:SHA256SUMS
ABCDEFGH1234567890abcdef+/==
";
        let parsed = parse_minisig_manifest(full).expect("valid 4-line minisig manifest");
        assert_eq!(
            parsed.untrusted_comment,
            "signature from landdive release key"
        );
        assert_eq!(parsed.signature_line, "RWR1234567890abcdef+/==");
        assert_eq!(
            parsed.trusted_comment.as_deref(),
            Some("timestamp:1766284800\tfile:SHA256SUMS")
        );
        assert_eq!(
            parsed.global_signature.as_deref(),
            Some("ABCDEFGH1234567890abcdef+/==")
        );

        let minimal = "untrusted comment: key\nRWR1234567890abcdef+/==\n";
        let parsed_min = parse_minisig_manifest(minimal).expect("valid 2-line minisig manifest");
        assert!(parsed_min.trusted_comment.is_none());
        assert!(parsed_min.global_signature.is_none());

        assert!(parse_minisig_manifest("not a minisig").is_none());
        assert!(parse_minisig_manifest("untrusted comment: k\nshort\n").is_none());
        assert!(
            parse_minisig_manifest(
                "untrusted comment: k\nRWR1234567890abcdef+/==\ntrusted comment: only3\n"
            )
            .is_none()
        );
    }

    #[test]
    fn signature_manifest_asset_detection_prefers_standard_minisig_name() {
        let found = find_signature_manifest_asset([
            (
                "SHA256SUMS.txt.minisig",
                "https://github.com/JonePoon/landdive/releases/download/v0.14.0/SHA256SUMS.txt.minisig",
            ),
            (
                "SHA256SUMS.minisig",
                "https://github.com/JonePoon/landdive/releases/download/v0.14.0/SHA256SUMS.minisig",
            ),
        ]);
        assert_eq!(
            found,
            Some(DetachedSignatureAsset {
                name: "SHA256SUMS.minisig".to_owned(),
                download_url: "https://github.com/JonePoon/landdive/releases/download/v0.14.0/SHA256SUMS.minisig".to_owned(),
            })
        );
        assert!(
            find_signature_manifest_asset([(
                "SHA256SUMS",
                "https://github.com/JonePoon/landdive/releases/download/v0.14.0/SHA256SUMS",
            )])
            .is_none()
        );
    }

    #[test]
    fn env_helpers_prefer_landdive_vars_and_fallback_to_legacy_freefall_vars() {
        assert!(!env_disables_auto_update_from(None, None));
        assert!(env_disables_auto_update_from(Some("1"), None));
        assert!(env_disables_auto_update_from(None, Some("true")));
        assert!(!env_disables_auto_update_from(Some("0"), Some("1")));
        assert!(!env_disables_auto_update_from(Some("false"), Some("1")));
        assert!(env_disables_auto_update_from(Some("   "), Some("1")));

        assert_eq!(
            configured_release_api_url_from(None, None),
            (DEFAULT_RELEASE_API_URL.to_owned(), false)
        );
        assert_eq!(
            configured_release_api_url_from(
                Some("https://mirror.landdive.ai/latest"),
                Some("https://legacy.example/latest")
            ),
            ("https://mirror.landdive.ai/latest".to_owned(), true)
        );
        assert_eq!(
            configured_release_api_url_from(None, Some("https://legacy.example/latest")),
            ("https://legacy.example/latest".to_owned(), true)
        );
    }

    #[test]
    fn url_validation_enforces_https_and_trusted_github_hosts() {
        assert!(
            validate_download_url(
                "https://github.com/JonePoon/landdive/releases/download/v0.14.0/SHA256SUMS",
                false
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "https://objects.githubusercontent.com/github-production-release-asset/123",
                false
            )
            .is_ok()
        );
        assert!(
            validate_download_url(
                "http://github.com/JonePoon/landdive/releases/latest",
                false
            )
            .is_err()
        );
        assert!(
            validate_download_url("https://evil.example.com/Landdive-setup.exe", false).is_err()
        );
        assert!(validate_download_url("http://127.0.0.1:8080/latest", true).is_ok());
        assert!(validate_download_url("http://example.com/latest", true).is_err());
    }

    #[test]
    fn install_kind_detection_covers_windows_and_linux_layouts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let user_dir = tmp
            .path()
            .join("AppDataLocal")
            .join("Programs")
            .join("Landdive");
        fs::create_dir_all(&user_dir)?;
        fs::write(user_dir.join("unins000.exe"), b"stub")?;
        let user_exe = user_dir.join("landdive.exe");
        let pf = tmp.path().join("Program Files");
        fs::create_dir_all(pf.join("Landdive"))?;
        fs::write(pf.join("Landdive").join("unins000.exe"), b"stub")?;
        let machine_exe = pf.join("Landdive").join("landdive.exe");

        assert_eq!(
            detect_install_kind_for(&user_exe, true, None, std::slice::from_ref(&pf)),
            InstallKind::WindowsInstaller {
                install_dir: user_dir,
                per_machine: false,
            }
        );
        assert_eq!(
            detect_install_kind_for(&machine_exe, true, None, std::slice::from_ref(&pf)),
            InstallKind::WindowsInstaller {
                install_dir: pf.join("Landdive"),
                per_machine: true,
            }
        );

        let portable_dir = tmp.path().join("Downloads").join("landdive");
        fs::create_dir_all(&portable_dir)?;
        assert_eq!(
            detect_install_kind_for(
                &portable_dir.join("landdive.exe"),
                true,
                None,
                std::slice::from_ref(&pf)
            ),
            InstallKind::WindowsPortable
        );

        assert_eq!(
            detect_install_kind_for(
                Path::new("C:\\Users\\alice\\scoop\\apps\\landdive\\current\\landdive.exe"),
                true,
                None,
                &[]
            ),
            InstallKind::WindowsScoop
        );
        assert_eq!(
            detect_install_kind_for(
                Path::new("C:\\Users\\alice\\scoop\\apps\\freefall\\current\\freefall.exe"),
                true,
                None,
                &[]
            ),
            InstallKind::WindowsScoop
        );
        assert_eq!(
            InstallKind::WindowsScoop.management_hint(),
            Some("Run `scoop update landdive` in PowerShell.")
        );

        assert_eq!(
            detect_install_kind_for(
                Path::new("/tmp/.mount_landdive/usr/bin/landdive"),
                false,
                Some(Path::new("/home/alice/Applications/Landdive.AppImage")),
                &[]
            ),
            InstallKind::LinuxAppImage {
                path: PathBuf::from("/home/alice/Applications/Landdive.AppImage"),
            }
        );

        assert!(matches!(
            detect_install_kind_for(
                Path::new("/nix/store/abc-landdive/bin/landdive"),
                false,
                None,
                &[]
            ),
            InstallKind::PackageManaged { .. }
        ));
        Ok(())
    }

    #[test]
    fn inno_setup_args_include_scope_dir_waitpid_and_optional_restart() {
        let args = build_inno_setup_args(
            Path::new(r"C:\Users\alice\AppData\Local\Programs\Landdive"),
            false,
            4242,
            true,
        );
        let strings: Vec<String> = args
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(strings.contains(&"/VERYSILENT".to_owned()));
        assert!(strings.contains(&"/CURRENTUSER".to_owned()));
        assert!(strings.contains(&"/CLOSEAPPLICATIONS".to_owned()));
        assert!(strings.contains(&"/WAITPID=4242".to_owned()));
        assert!(strings.contains(&"/RESTARTLANDDIVE=1".to_owned()));
        assert!(
            strings.contains(&r"/DIR=C:\Users\alice\AppData\Local\Programs\Landdive".to_owned())
        );

        let machine_args: Vec<String> =
            build_inno_setup_args(Path::new(r"C:\Program Files\Landdive"), true, 99, false)
                .into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
        assert!(machine_args.contains(&"/ALLUSERS".to_owned()));
        assert!(!machine_args.iter().any(|s| s.contains("RESTARTLANDDIVE")));
    }

    #[test]
    fn cleanup_staged_updates_removes_installed_legacy_and_partial_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let legacy_old_exe = tmp.path().join("Freefall-0.13.1-x86_64-setup.exe");
        let old_exe = tmp.path().join("Landdive-0.13.9-x86_64-setup.exe");
        let cur_exe = tmp.path().join("Landdive-0.14.0-x86_64-setup.exe");
        let newer_exe = tmp.path().join("Landdive-0.15.0-x86_64-setup.exe");
        let part = tmp.path().join("Landdive-0.15.0-x86_64-setup.exe.123.part");
        for p in [&legacy_old_exe, &old_exe, &cur_exe, &newer_exe, &part] {
            fs::write(p, b"data")?;
        }

        cleanup_staged_updates_in(tmp.path(), "0.14.0", SystemTime::now());
        assert!(!legacy_old_exe.exists());
        assert!(!old_exe.exists());
        assert!(!cur_exe.exists());
        assert!(!part.exists());
        assert!(newer_exe.exists());
        Ok(())
    }

    #[test]
    fn appimage_replacement_overwrites_target_atomically() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let staged = tmp.path().join("staged.AppImage");
        let target = tmp.path().join("Landdive.AppImage");
        fs::write(&staged, b"new-appimage-bytes")?;
        fs::write(&target, b"old-appimage-bytes")?;

        replace_appimage_file(&staged, &target)?;
        assert_eq!(fs::read(&target)?, b"new-appimage-bytes");
        assert!(!staged.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
        Ok(())
    }

    #[tokio::test]
    async fn end_to_end_check_download_and_sha256_verification_with_mock_server() -> Result<()> {
        let payload = b"fake-inno-setup-installer-payload-0.14.0".to_vec();
        let good_sha = hex_lower(&Sha256::digest(&payload));
        let bad_sha = "0".repeat(64);
        let asset_name = "Landdive-0.14.0-x86_64-setup.exe";

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base = format!("http://{addr}");

        let good_sums = format!("{good_sha}  {asset_name}\n");
        let bad_sums = format!("{bad_sha}  {asset_name}\n");
        let latest_json = json!({
            "tag_name": "v0.14.0",
            "html_url": format!("{base}/releases/tag/v0.14.0"),
            "body": "Landdive commercial Windows installer & auto-updater.",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("{base}/download/{asset_name}"),
                    "size": payload.len(),
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{base}/download/SHA256SUMS.txt"),
                    "size": good_sums.len(),
                },
                {
                    "name": "SHA256SUMS.minisig",
                    "browser_download_url": format!("{base}/download/SHA256SUMS.minisig"),
                    "size": 128,
                }
            ]
        });

        let payload_clone = payload.clone();
        let app = Router::new()
            .route(
                "/latest",
                get({
                    let body = latest_json.to_string();
                    move || {
                        let body = body.clone();
                        async move {
                            (
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body,
                            )
                        }
                    }
                }),
            )
            .route(
                &format!("/download/{asset_name}"),
                get(move || {
                    let payload = payload_clone.clone();
                    async move { payload }
                }),
            )
            .route(
                "/download/SHA256SUMS.txt",
                get(move || {
                    let good_sums = good_sums.clone();
                    async move { good_sums }
                }),
            )
            .route(
                "/download/BADSUMS",
                get(move || {
                    let bad_sums = bad_sums.clone();
                    async move { bad_sums }
                }),
            );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let kind = InstallKind::WindowsInstaller {
            install_dir: PathBuf::from(r"C:\Users\test\AppData\Local\Programs\Landdive"),
            per_machine: false,
        };

        // Older local version detects available update (including SHA256SUMS.txt fallback).
        let outcome = check_for_update_from(
            &format!("{base}/latest"),
            &Version::parse("0.13.1")?,
            &kind,
            true,
        )
        .await?;
        let release = match outcome {
            UpdateCheckOutcome::Available { release, .. } => release,
            other => panic!("expected Available, got {other:?}"),
        };
        assert_eq!(release.version, Version::parse("0.14.0")?);
        assert!(release.has_verifiable_asset());
        assert_eq!(
            release.asset.as_ref().map(|a| a.name.as_str()),
            Some("Landdive-0.14.0-x86_64-setup.exe")
        );

        // Same version reports up to date.
        let up_to_date = check_for_update_from(
            &format!("{base}/latest"),
            &Version::parse("0.14.0")?,
            &kind,
            true,
        )
        .await?;
        assert!(matches!(up_to_date, UpdateCheckOutcome::UpToDate { .. }));

        // Valid SHA-256 download succeeds and stages the file.
        let staging = tempfile::tempdir()?;
        let mut saw_verifying = false;
        let staged = download_and_verify_into(&release, staging.path(), true, |p| {
            if matches!(p, UpdateProgress::Verifying) {
                saw_verifying = true;
            }
        })
        .await?;
        assert!(saw_verifying);
        assert_eq!(fs::read(&staged)?, payload);

        // Tampered / mismatched SHA-256 is rejected and leaves no staged file behind.
        let bad_staging = tempfile::tempdir()?;
        let mut bad_release = release.clone();
        bad_release.checksums_url = Some(format!("{base}/download/BADSUMS"));
        let err = download_and_verify_into(&bad_release, bad_staging.path(), true, |_| {})
            .await
            .expect_err("checksum mismatch must fail");
        assert!(err.to_string().contains("SHA-256 verification failed"));
        assert!(fs::read_dir(bad_staging.path())?.next().is_none());

        server.abort();
        Ok(())
    }
}
