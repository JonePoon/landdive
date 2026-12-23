//! Persistent user configuration (`config.toml` with legacy `session.json` fallback).
use std::{
    env,
    fmt,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    actions::Actions,
    audio_devices::validate_device_name,
    brand::CONFIG_DIR_NAME,
    options::{BarTheme, IosView, Monitors, PortalInputMode, WakeConfig},
    secrets,
};

pub const CONFIG_TOML_NAME: &str = "config.toml";
pub const LEGACY_JSON_NAME: &str = "session.json";
pub const LEGACY_CONFIG_DIR_NAME: &str = "freefall";
pub const CURRENT_SCHEMA_VERSION: u32 = 2;
pub const REASONING_EFFORTS: &[&str] = &["none", "xlow", "low", "medium", "high", "xhigh"];
pub const DEFAULT_REASONING_EFFORT: &str = "low";
pub const DEFAULT_FPS: f64 = 10.0;
pub const DEFAULT_MIC: bool = true;
pub const DEFAULT_AUTO_UPDATE: bool = true;
pub const PLANNER_INTERVAL: std::ops::RangeInclusive<u64> = 5..=3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewChange {
    IntervalSeconds(u64),
    ReviewOnReport(bool),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlannerConfig {
    pub enabled: bool,
    pub model: String,
    pub interval_seconds: u64,
    pub review_on_report: bool,
    pub use_audio_settings: bool,
    pub reasoning_effort: String,
    /// `fast` (sent as `priority`) or another Codex service tier; empty uses the default.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub service_tier: String,
    #[serde(alias = "meta_prompt", skip_serializing_if = "String::is_empty")]
    pub instructions: String,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: "gpt-6.3-astra".into(),
            interval_seconds: 15,
            review_on_report: true,
            use_audio_settings: false,
            reasoning_effort: "low".into(),
            service_tier: String::new(),
            instructions: String::new(),
        }
    }
}

impl PlannerConfig {
    pub fn apply_review_change(&mut self, change: ReviewChange) -> Result<()> {
        match change {
            ReviewChange::IntervalSeconds(seconds) => {
                Self::validate_interval(seconds)?;
                self.interval_seconds = seconds;
            }
            ReviewChange::ReviewOnReport(enabled) => self.review_on_report = enabled,
        }
        Ok(())
    }

    fn validate_interval(seconds: u64) -> Result<()> {
        ensure!(
            PLANNER_INTERVAL.contains(&seconds),
            "Use a planner interval between 5 and 3600 seconds"
        );
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.model.is_empty()
                && self.model.len() <= 128
                && !self
                    .model
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            "Use a non-empty planner model name without spaces"
        );
        ensure!(
            is_identifier(&self.reasoning_effort),
            "Use a planner reasoning_effort such as low, medium, high or xhigh"
        );
        ensure!(
            self.service_tier.is_empty() || is_identifier(&self.service_tier),
            "Use a planner service_tier such as fast, or leave it empty"
        );
        Self::validate_interval(self.interval_seconds)
    }

    /// The Codex `service_tier` request value, if any.
    pub fn request_service_tier(&self) -> Option<&str> {
        match self.service_tier.as_str() {
            "" | "default" => None,
            "fast" => Some("priority"),
            tier => Some(tier),
        }
    }

    /// Whether fast/priority processing is enabled for planner turns.
    pub fn fast_mode(&self) -> bool {
        matches!(self.service_tier.as_str(), "fast" | "priority")
    }

    /// Toggle fast/priority processing for planner turns.
    pub fn set_fast_mode(&mut self, fast: bool) {
        self.service_tier = if fast {
            "fast".into()
        } else {
            String::new()
        };
    }
}

fn is_identifier(value: &str) -> bool {
    (1..=32).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigFormat {
    Toml,
    Json,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WakeWordTable {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_phrases: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_phrases: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chimes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_dir: Option<PathBuf>,
}

impl From<&WakeConfig> for WakeWordTable {
    fn from(cfg: &WakeConfig) -> Self {
        let threshold = (f64::from(cfg.threshold) * 1000.0).round() / 1000.0;
        Self {
            enabled: Some(cfg.enabled),
            start_phrases: Some(cfg.start_phrases.clone()),
            stop_phrases: Some(cfg.stop_phrases.clone()),
            threshold: Some(threshold),
            chimes: Some(cfg.chimes),
            model_dir: cfg
                .model_dir
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
                .cloned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WakeWordSetting {
    Flag(bool),
    Table(WakeWordTable),
}

impl WakeWordSetting {
    pub fn into_wake_config(self) -> WakeConfig {
        let mut wake = WakeConfig::default();
        match self {
            Self::Flag(enabled) => wake.enabled = enabled,
            Self::Table(table) => {
                if let Some(enabled) = table.enabled {
                    wake.enabled = enabled;
                }
                if let Some(phrases) = table.start_phrases {
                    wake.start_phrases = phrases.into_iter().map(|p| p.trim().to_owned()).collect();
                }
                if let Some(phrases) = table.stop_phrases {
                    wake.stop_phrases = phrases.into_iter().map(|p| p.trim().to_owned()).collect();
                }
                if let Some(threshold) = table.threshold {
                    wake.threshold = threshold as f32;
                }
                if let Some(chimes) = table.chimes {
                    wake.chimes = chimes;
                }
                if let Some(model_dir) = table.model_dir
                    && !model_dir.as_os_str().is_empty()
                {
                    wake.model_dir = Some(model_dir);
                }
            }
        }
        wake
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_at_startup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_on_top: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar_theme: Option<BarTheme>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_to_tray: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_memory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ink_ttl_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_hotkey: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typewriter: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hyprland_bindings: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portal_input: Option<PortalInputMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitors: Option<Monitors>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_connect: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speak_labels: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_word: Option<WakeWordSetting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner: Option<PlannerConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm: Option<crate::llm::LlmConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt: Option<crate::llm::SttConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_wda_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_mjpeg_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_view: Option<IosView>,
    #[serde(skip_serializing_if = "Actions::is_empty")]
    pub(crate) actions: Actions,
}

impl fmt::Debug for ConfigFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_license = self.license_key.as_deref().map(|raw| {
            if raw.trim().is_empty() {
                ""
            } else {
                "[REDACTED]"
            }
        });
        f.debug_struct("ConfigFile")
            .field("schema_version", &self.schema_version)
            .field("license_key", &redacted_license)
            .field("launch_at_startup", &self.launch_at_startup)
            .field("keep_on_top", &self.keep_on_top)
            .field("bar_theme", &self.bar_theme)
            .field("close_to_tray", &self.close_to_tray)
            .field("auto_update", &self.auto_update)
            .field("task_memory", &self.task_memory)
            .field("mic", &self.mic)
            .field("mic_device", &self.mic_device)
            .field("system_audio", &self.system_audio)
            .field("overlay", &self.overlay)
            .field("ink_ttl_secs", &self.ink_ttl_secs)
            .field("global_hotkey", &self.global_hotkey)
            .field("typewriter", &self.typewriter)
            .field("hyprland_bindings", &self.hyprland_bindings)
            .field("portal_input", &self.portal_input)
            .field("monitors", &self.monitors)
            .field("auto_connect", &self.auto_connect)
            .field("play_audio", &self.play_audio)
            .field("speaker_device", &self.speaker_device)
            .field("speak_labels", &self.speak_labels)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("fps", &self.fps)
            .field("timeout", &self.timeout)
            .field("context", &self.context)
            .field("wake_word", &self.wake_word)
            .field("planner", &self.planner)
            .field("llm", &self.llm)
            .field("stt", &self.stt)
            .field("ios_wda_url", &self.ios_wda_url)
            .field("ios_mjpeg_url", &self.ios_mjpeg_url)
            .field("ios_view", &self.ios_view)
            .field("actions", &self.actions)
            .finish()
    }
}

impl ConfigFile {
    fn protect_secrets(&mut self) {
        if let Some(llm) = &mut self.llm {
            if !llm.api_key.trim().is_empty() && !secrets::is_protected(&llm.api_key) {
                llm.api_key = secrets::protect_api_key(&llm.api_key);
            }
            if let Some(grounder) = &mut llm.grounder
                && !grounder.api_key.trim().is_empty()
                && !secrets::is_protected(&grounder.api_key)
            {
                grounder.api_key = secrets::protect_api_key(&grounder.api_key);
            }
        }
        if let Some(stt) = &mut self.stt
            && !stt.api_key.trim().is_empty()
            && !secrets::is_protected(&stt.api_key)
        {
            stt.api_key = secrets::protect_api_key(&stt.api_key);
        }
    }

    fn unprotect_secrets(&mut self) {
        if let Some(llm) = &mut self.llm {
            if !llm.api_key.is_empty() {
                llm.api_key = secrets::unprotect_api_key(&llm.api_key);
            }
            if let Some(grounder) = &mut llm.grounder
                && !grounder.api_key.is_empty()
            {
                grounder.api_key = secrets::unprotect_api_key(&grounder.api_key);
            }
        }
        if let Some(stt) = &mut self.stt
            && !stt.api_key.is_empty()
        {
            stt.api_key = secrets::unprotect_api_key(&stt.api_key);
        }
    }
    pub fn resolved_wake_config(&self) -> WakeConfig {
        self.wake_word
            .clone()
            .map(WakeWordSetting::into_wake_config)
            .unwrap_or_default()
    }

    pub fn set_wake_config(&mut self, cfg: &WakeConfig) {
        self.wake_word = Some(WakeWordSetting::Table(WakeWordTable::from(cfg)));
    }

    pub fn validate(&self) -> Result<()> {
        self.actions.validate()?;
        if let Some(effort) = &self.reasoning_effort {
            ensure!(
                REASONING_EFFORTS.contains(&effort.as_str()),
                "Use reasoning_effort of none, xlow, low, medium, high, or xhigh"
            );
        }
        if let Some(fps) = self.fps {
            ensure!(
                fps.is_finite()
                    && fps > 0.0
                    && fps <= 30.0
                    && Duration::try_from_secs_f64(1.0 / fps).is_ok(),
                "Use a positive frame rate up to 30"
            );
        }
        if let Some(seconds) = self.timeout {
            ensure!(
                Duration::try_from_secs_f64(seconds).is_ok_and(
                    |d| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some()
                ),
                "Use a positive, finite timeout"
            );
        }
        if let Some(ttl) = self.ink_ttl_secs {
            ensure!(
                ttl <= 600,
                "Use ink_ttl_secs between 0 and 600 seconds"
            );
        }
        if let Some(monitors) = &self.monitors {
            monitors.validate()?;
        }
        if let Some(device) = &self.mic_device {
            validate_device_name(device)?;
        }
        if let Some(device) = &self.speaker_device {
            validate_device_name(device)?;
        }
        self.resolved_wake_config().validate()?;
        if let Some(planner) = &self.planner {
            planner.validate()?;
        }
        if let Some(llm) = &self.llm {
            llm.validate()?;
        }
        if let Some(stt) = &self.stt {
            stt.validate()?;
        }
        Ok(())
    }

    pub fn parse_str(content: &str, path: &Path) -> Result<Self> {
        let mut parsed = match explicit_format(path) {
            Some(ConfigFormat::Json) => serde_json::from_str::<Self>(content)
                .with_context(|| format!("Parsing JSON config {}", path.display()))?,
            Some(ConfigFormat::Toml) => toml::from_str::<Self>(content)
                .with_context(|| format!("Parsing TOML config {}", path.display()))?,
            None => {
                if content.trim_start().starts_with('{') {
                    serde_json::from_str::<Self>(content)
                        .or_else(|_| toml::from_str::<Self>(content))
                        .with_context(|| format!("Parsing {}", path.display()))?
                } else {
                    toml::from_str::<Self>(content)
                        .or_else(|_| serde_json::from_str::<Self>(content))
                        .with_context(|| format!("Parsing {}", path.display()))?
                }
            }
        };
        parsed.unprotect_secrets();
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
        Self::parse_str(&content, path)
    }

    pub fn to_formatted_string(&self, format: ConfigFormat) -> Result<String> {
        self.validate()?;
        match format {
            ConfigFormat::Toml => {
                let mut out =
                    toml::to_string_pretty(self).context("Serializing configuration as TOML")?;
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                Ok(out)
            }
            ConfigFormat::Json => {
                let mut out = serde_json::to_string_pretty(self)
                    .context("Serializing configuration as JSON")?;
                out.push('\n');
                Ok(out)
            }
        }
    }

    /// Atomically validate, encrypt stored API keys (Windows DPAPI), and write this config to `path`.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let format = save_format_for_path(path);
        let mut to_store = self.clone();
        to_store.protect_secrets();
        let rendered = to_store.to_formatted_string(format)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Creating config directory {}", parent.display()))?;
        let mut temp = NamedTempFile::new_in(parent)
            .with_context(|| format!("Creating temporary file in {}", parent.display()))?;
        temp.write_all(rendered.as_bytes())
            .with_context(|| format!("Writing {}", path.display()))?;
        temp.as_file()
            .sync_all()
            .with_context(|| format!("Syncing {}", path.display()))?;
        temp.persist(path)
            .map_err(|e| e.error)
            .with_context(|| format!("Replacing {}", path.display()))?;
        Ok(())
    }
}

pub fn default_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }
}

/// Directory for ephemeral per-user state files (`$XDG_STATE_HOME/landdive` on Unix,
/// `%LOCALAPPDATA%\landdive` on Windows).
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("state"))
            })
            .map(|dir| dir.join(CONFIG_DIR_NAME))
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))
            .map(|dir| dir.join(CONFIG_DIR_NAME))
    }
}

pub fn default_toml_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join(CONFIG_DIR_NAME).join(CONFIG_TOML_NAME))
}

pub fn legacy_json_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join(CONFIG_DIR_NAME).join(LEGACY_JSON_NAME))
}

fn atomic_copy_file(src: &Path, dst: &Path) -> Result<()> {
    let bytes =
        std::fs::read(src).with_context(|| format!("Reading legacy config {}", src.display()))?;
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Creating config directory {}", parent.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("Creating temporary file in {}", parent.display()))?;
    temp.write_all(&bytes)
        .with_context(|| format!("Writing migrated config {}", dst.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("Syncing migrated config {}", dst.display()))?;
    temp.persist(dst)
        .map_err(|e| e.error)
        .with_context(|| format!("Replacing migrated config {}", dst.display()))?;
    Ok(())
}

/// Perform a one-time safe migration from `<config_dir>/freefall/config.toml` (or legacy
/// `session.json`) into `<config_dir>/landdive/` when no Landdive config exists yet.
///
/// Returns `Ok(true)` if a file was migrated, `Ok(false)` if nothing needed migration.
pub fn migrate_legacy_config_in(config_dir: &Path) -> Result<bool> {
    let new_dir = config_dir.join(CONFIG_DIR_NAME);
    let new_toml = new_dir.join(CONFIG_TOML_NAME);
    let new_json = new_dir.join(LEGACY_JSON_NAME);
    if new_toml.symlink_metadata().is_ok() || new_json.symlink_metadata().is_ok() {
        return Ok(false);
    }

    let old_dir = config_dir.join(LEGACY_CONFIG_DIR_NAME);
    let old_toml = old_dir.join(CONFIG_TOML_NAME);
    if old_toml.is_file() {
        if let Ok(cfg) = ConfigFile::load_from_path(&old_toml) {
            cfg.save_to_path(&new_toml)?;
        } else {
            atomic_copy_file(&old_toml, &new_toml)?;
        }
        return Ok(true);
    }

    let old_json = old_dir.join(LEGACY_JSON_NAME);
    if old_json.is_file() {
        if let Ok(cfg) = ConfigFile::load_from_path(&old_json) {
            cfg.save_to_path(&new_toml)?;
        } else {
            atomic_copy_file(&old_json, &new_json)?;
        }
        return Ok(true);
    }

    Ok(false)
}

/// Perform one-time config migration in the platform default config directory.
pub fn migrate_legacy_config() -> Result<bool> {
    let Some(dir) = default_config_dir() else {
        return Ok(false);
    };
    migrate_legacy_config_in(&dir)
}

pub fn resolve_load_path_in(config_dir: Option<&Path>, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    let base_dir = config_dir?;
    let dir = base_dir.join(CONFIG_DIR_NAME);
    let toml_path = dir.join(CONFIG_TOML_NAME);
    if toml_path.symlink_metadata().is_ok() {
        return Some(toml_path);
    }
    let json_path = dir.join(LEGACY_JSON_NAME);
    if json_path.symlink_metadata().is_ok() {
        return Some(json_path);
    }
    if migrate_legacy_config_in(base_dir).unwrap_or(false) {
        if toml_path.symlink_metadata().is_ok() {
            return Some(toml_path);
        }
        if json_path.symlink_metadata().is_ok() {
            return Some(json_path);
        }
    }
    None
}

pub fn resolve_load_path(explicit: Option<&Path>) -> Option<PathBuf> {
    resolve_load_path_in(default_config_dir().as_deref(), explicit)
}

/// Target file for automatic writes: explicit `--config`/`--session-config` if provided,
/// otherwise `$XDG_CONFIG_HOME/landdive/config.toml` (or `%APPDATA%\landdive\config.toml`).
pub fn resolve_save_path_in(config_dir: Option<&Path>, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    config_dir
        .map(|dir| dir.join(CONFIG_DIR_NAME).join(CONFIG_TOML_NAME))
        .context("Could not determine configuration directory")
}

pub fn resolve_save_path(explicit: Option<&Path>) -> Result<PathBuf> {
    resolve_save_path_in(default_config_dir().as_deref(), explicit)
}

pub fn explicit_format(path: &Path) -> Option<ConfigFormat> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("json") {
        Some(ConfigFormat::Json)
    } else if ext.eq_ignore_ascii_case("toml") {
        Some(ConfigFormat::Toml)
    } else {
        None
    }
}

pub fn save_format_for_path(path: &Path) -> ConfigFormat {
    explicit_format(path).unwrap_or(ConfigFormat::Toml)
}

pub fn display_path(path: &Path) -> String {
    #[cfg(not(windows))]
    if let Some(home) = env::var_os("HOME")
        && let Ok(rel) = path.strip_prefix(Path::new(&home))
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// Split a command string into argv tokens with basic single/double-quote support.
pub fn parse_argv(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\'
                    && let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\')
                {
                    current.push(chars.next().unwrap());
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_token = true;
                    } else {
                        bail!("Trailing backslash in command");
                    }
                }
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
            Some(_) => unreachable!(),
        }
    }
    if quote.is_some() {
        bail!("Unclosed quote in command");
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Format an argv slice into a single editable command line that round-trips via `parse_argv`.
pub fn format_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
            {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Action;

    #[test]
    fn toml_and_json_round_trip_all_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = ConfigFile {
            schema_version: Some(CURRENT_SCHEMA_VERSION),
            license_key: Some("LDIVE1.testpayload.testsig".into()),
            launch_at_startup: Some(true),
            keep_on_top: Some(true),
            bar_theme: Some(BarTheme::Dark),
            close_to_tray: Some(true),
            auto_update: Some(false),
            task_memory: Some(true),
            mic: Some(true),
            mic_device: Some("alsa_input.usb-Blue_Yeti-00.mono-fallback".into()),
            system_audio: Some(true),
            overlay: Some(false),
            ink_ttl_secs: Some(10),
            global_hotkey: Some(true),
            typewriter: Some(true),
            hyprland_bindings: Some(false),
            portal_input: Some(PortalInputMode::Dbus),
            monitors: Some(Monitors::All),
            auto_connect: Some(true),
            play_audio: Some(true),
            speaker_device: Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into()),
            speak_labels: Some(true),
            reasoning_effort: Some("medium".into()),
            fps: Some(15.0),
            timeout: Some(120.0),
            context: Some("Be brief.".into()),
            wake_word: None,
            planner: Some(PlannerConfig {
                enabled: true,
                reasoning_effort: "xhigh".into(),
                service_tier: "fast".into(),
                instructions: "Keep the queue moving.".into(),
                ..Default::default()
            }),
            llm: None,
            stt: None,
            ios_wda_url: Some("http://127.0.0.1:8100".into()),
            ios_mjpeg_url: Some("off".into()),
            ios_view: Some(IosView::Text),
            actions: Actions::default(),
        };
        cfg.set_wake_config(&WakeConfig {
            enabled: true,
            start_phrases: vec!["hey freefall".into(), "ok freefall".into()],
            stop_phrases: vec!["stop freefall".into()],
            threshold: 0.35,
            chimes: false,
            model_dir: Some(PathBuf::from("/tmp/kws")),
        });
        cfg.actions.insert(
            "workspace 10".into(),
            Action {
                description: "Switch to workspace 10".into(),
                argv: vec![
                    "hyprctl".into(),
                    "dispatch".into(),
                    "workspace".into(),
                    "10".into(),
                ],
            },
        );

        let toml_path = dir.path().join("config.toml");
        cfg.save_to_path(&toml_path)?;
        let raw_toml = std::fs::read_to_string(&toml_path)?;
        assert!(raw_toml.contains("bar_theme = \"dark\""));
        assert!(raw_toml.contains("task_memory = true"));
        assert!(raw_toml.contains("reasoning_effort = \"xhigh\""));
        assert!(raw_toml.contains("service_tier = \"fast\""));
        assert!(raw_toml.contains("mic_device = \"alsa_input.usb-Blue_Yeti-00.mono-fallback\""));
        assert!(
            raw_toml.contains("speaker_device = \"alsa_output.pci-0000_00_1f.3.analog-stereo\"")
        );
        assert!(raw_toml.contains("portal_input = \"dbus\""));
        assert!(raw_toml.contains("monitors = \"all\""));
        assert!(raw_toml.contains("ios_wda_url = \"http://127.0.0.1:8100\""));
        assert!(raw_toml.contains("ios_mjpeg_url = \"off\""));
        assert!(raw_toml.contains("ios_view = \"text\""));
        assert!(raw_toml.contains("threshold = 0.35"));
        assert!(raw_toml.contains("[actions.\"workspace 10\"]"));
        let loaded_toml = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(loaded_toml, cfg);

        let json_path = dir.path().join("session.json");
        cfg.save_to_path(&json_path)?;
        let loaded_json = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(loaded_json, cfg);
        Ok(())
    }

    #[test]
    fn invalid_config_values_are_rejected() {
        let bad_effort = ConfigFile {
            reasoning_effort: Some("extreme".into()),
            ..Default::default()
        };
        assert!(bad_effort.validate().is_err());

        let bad_fps = ConfigFile {
            fps: Some(0.0),
            ..Default::default()
        };
        assert!(bad_fps.validate().is_err());

        let bad_timeout = ConfigFile {
            timeout: Some(-5.0),
            ..Default::default()
        };
        assert!(bad_timeout.validate().is_err());

        let bad_mic_device = ConfigFile {
            mic_device: Some("bad\ndevice".into()),
            ..Default::default()
        };
        assert!(bad_mic_device.validate().is_err());

        let bad_speaker_device = ConfigFile {
            speaker_device: Some("bad\0speaker".into()),
            ..Default::default()
        };
        assert!(bad_speaker_device.validate().is_err());

        let bad_ink_ttl = ConfigFile {
            ink_ttl_secs: Some(601),
            ..Default::default()
        };
        assert!(bad_ink_ttl.validate().is_err());

        let ok_ink_ttl_zero = ConfigFile {
            ink_ttl_secs: Some(0),
            global_hotkey: Some(false),
            ..Default::default()
        };
        assert!(ok_ink_ttl_zero.validate().is_ok());

        let ok_ink_ttl_max = ConfigFile {
            ink_ttl_secs: Some(600),
            ..Default::default()
        };
        assert!(ok_ink_ttl_max.validate().is_ok());

        let ok_xhigh_effort = ConfigFile {
            reasoning_effort: Some("xhigh".into()),
            ..Default::default()
        };
        assert!(ok_xhigh_effort.validate().is_ok());

        for planner in [
            PlannerConfig {
                reasoning_effort: String::new(),
                ..Default::default()
            },
            PlannerConfig {
                service_tier: "Fast mode".into(),
                ..Default::default()
            },
        ] {
            assert!(planner.validate().is_err(), "{planner:?}");
        }
    }

    #[test]
    fn planner_fast_tier_is_sent_as_priority_and_fast_mode_toggles() {
        let tier = |service_tier: &str| {
            PlannerConfig {
                service_tier: service_tier.into(),
                ..Default::default()
            }
            .request_service_tier()
            .map(str::to_owned)
        };
        assert_eq!(tier(""), None);
        assert_eq!(tier("default"), None);
        assert_eq!(tier("fast").as_deref(), Some("priority"));
        assert_eq!(tier("ultrafast").as_deref(), Some("ultrafast"));

        let mut planner = PlannerConfig::default();
        assert_eq!(planner.reasoning_effort, "low");
        assert!(!planner.fast_mode());
        planner.set_fast_mode(true);
        assert!(planner.fast_mode());
        assert_eq!(planner.service_tier, "fast");
        assert_eq!(planner.request_service_tier(), Some("priority"));
        planner.service_tier = "priority".into();
        assert!(planner.fast_mode());
        planner.set_fast_mode(false);
        assert!(!planner.fast_mode());
        assert!(planner.service_tier.is_empty());
        assert_eq!(planner.request_service_tier(), None);
    }

    #[test]
    fn argv_parser_and_formatter_round_trip() -> Result<()> {
        let cases = [
            vec!["hyprctl", "dispatch", "workspace", "10"],
            vec!["sh", "-c", "echo \"hello world\""],
            vec!["notify-send", "Title with spaces", "a\\b"],
        ];
        for case in cases {
            let expected: Vec<String> = case.into_iter().map(String::from).collect();
            let formatted = format_argv(&expected);
            let parsed = parse_argv(&formatted)?;
            assert_eq!(parsed, expected);
        }
        assert!(parse_argv("echo \"unclosed").is_err());
        assert!(parse_argv("echo trailing\\").is_err());
        Ok(())
    }

    #[test]
    fn xdg_discovery_prefers_config_toml_and_falls_back_to_session_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("landdive");
        let toml_path = freefall_dir.join(CONFIG_TOML_NAME);
        let json_path = freefall_dir.join(LEGACY_JSON_NAME);

        // Neither file exists yet.
        assert_eq!(resolve_load_path_in(Some(dir.path()), None), None);
        assert_eq!(resolve_save_path_in(Some(dir.path()), None)?, toml_path);

        // Legacy session.json is picked up as fallback.
        std::fs::create_dir_all(&freefall_dir)?;
        std::fs::write(&json_path, r#"{"context":"from json"}"#)?;
        assert_eq!(
            resolve_load_path_in(Some(dir.path()), None),
            Some(json_path.clone())
        );
        // Saves still target config.toml by default.
        assert_eq!(resolve_save_path_in(Some(dir.path()), None)?, toml_path);

        // Once config.toml exists, it takes precedence over session.json.
        std::fs::write(&toml_path, "context = \"from toml\"\n")?;
        assert_eq!(
            resolve_load_path_in(Some(dir.path()), None),
            Some(toml_path.clone())
        );

        // Explicit path always wins for both load and save.
        let custom = dir.path().join("custom.json");
        assert_eq!(
            resolve_load_path_in(Some(dir.path()), Some(&custom)),
            Some(custom.clone())
        );
        assert_eq!(
            resolve_save_path_in(Some(dir.path()), Some(&custom))?,
            custom
        );
        Ok(())
    }

    #[test]
    fn extensionless_config_parses_both_toml_and_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_no_ext = dir.path().join("myconfig");
        std::fs::write(&toml_no_ext, "bar_theme = \"dark\"\nfps = 12.0\n")?;
        let parsed = ConfigFile::load_from_path(&toml_no_ext)?;
        assert_eq!(parsed.bar_theme, Some(BarTheme::Dark));
        assert_eq!(parsed.fps, Some(12.0));

        let json_no_ext = dir.path().join("myjson");
        std::fs::write(&json_no_ext, r#"{"bar_theme":"dark","fps":15}"#)?;
        let parsed = ConfigFile::load_from_path(&json_no_ext)?;
        assert_eq!(parsed.bar_theme, Some(BarTheme::Dark));
        assert_eq!(parsed.fps, Some(15.0));
        Ok(())
    }

    #[test]
    fn close_to_tray_round_trips_in_toml_and_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_path = dir.path().join("config.toml");
        let cfg = ConfigFile {
            close_to_tray: Some(true),
            ..ConfigFile::default()
        };
        cfg.save_to_path(&toml_path)?;
        let reloaded = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(reloaded.close_to_tray, Some(true));

        let json_path = dir.path().join("session.json");
        std::fs::write(&json_path, r#"{"close_to_tray":false}"#)?;
        let parsed = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(parsed.close_to_tray, Some(false));
        Ok(())
    }

    #[test]
    fn llm_and_stt_settings_round_trip_and_validate() -> Result<()> {
        use crate::llm::{
            AgentMode, LlmConfig, LlmProviderKind, SttConfig,
            config::{GrounderConfig, SttBackendKind},
        };

        let dir = tempfile::tempdir()?;
        let mut llm = LlmConfig::default();
        llm.apply_preset("deepseek");
        llm.api_key = "sk-test-config-key".into();
        llm.agent_mode = AgentMode::Guide;
        llm.uia_enabled = false;
        llm.instant_commands = false;
        llm.max_steps = 30;
        llm.confirm_dangerous = false;
        let mut grounder = GrounderConfig::default();
        grounder.apply_preset("qwen");
        grounder.enabled = true;
        grounder.model = "qwen2.5-vl-7b-instruct".into();
        grounder.api_key = "sk-grounder-test-key".into();
        llm.grounder = Some(grounder);

        let stt = SttConfig {
            enabled: true,
            backend: SttBackendKind::OpenAiCompatible,
            preset: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "whisper-1".into(),
            api_key: String::new(),
            api_key_env: "OPENAI_API_KEY".into(),
            language: "zh".into(),
        };

        let cfg = ConfigFile {
            llm: Some(llm.clone()),
            stt: Some(stt.clone()),
            ..ConfigFile::default()
        };

        let toml_path = dir.path().join("config.toml");
        cfg.save_to_path(&toml_path)?;
        let raw_toml = std::fs::read_to_string(&toml_path)?;
        assert!(raw_toml.contains("[llm]"));
        assert!(raw_toml.contains("preset = \"deepseek\""));
        assert!(raw_toml.contains("agent_mode = \"guide\""));
        assert!(raw_toml.contains("instant_commands = false"));
        assert!(raw_toml.contains("[llm.grounder]"));
        assert!(raw_toml.contains("model = \"qwen2.5-vl-7b-instruct\""));
        assert!(raw_toml.contains("[stt]"));
        assert!(raw_toml.contains("backend = \"openai-compatible\""));
        assert!(raw_toml.contains("model = \"whisper-1\""));
        let reloaded_toml = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(reloaded_toml, cfg);

        let json_path = dir.path().join("session.json");
        cfg.save_to_path(&json_path)?;
        let reloaded_json = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(reloaded_json, cfg);

        // Windows native offline STT preset round-trips with empty base_url cleanly.
        let mut native_stt = SttConfig::default();
        native_stt.apply_preset("windows-native");
        native_stt.enabled = true;
        let native_cfg = ConfigFile {
            stt: Some(native_stt),
            ..ConfigFile::default()
        };
        let native_path = dir.path().join("native-stt.toml");
        native_cfg.save_to_path(&native_path)?;
        let native_raw = std::fs::read_to_string(&native_path)?;
        assert!(native_raw.contains("backend = \"windows-native\""));
        assert_eq!(ConfigFile::load_from_path(&native_path)?, native_cfg);

        let bad_llm = ConfigFile {
            llm: Some(LlmConfig {
                provider: LlmProviderKind::OpenAiCompatible,
                base_url: "ftp://invalid.example".into(),
                ..LlmConfig::default()
            }),
            ..ConfigFile::default()
        };
        assert!(bad_llm.validate().is_err());

        let bad_grounder = ConfigFile {
            llm: Some(LlmConfig {
                grounder: Some(GrounderConfig {
                    enabled: true,
                    base_url: "ftp://bad-grounder.example".into(),
                    ..GrounderConfig::default()
                }),
                ..LlmConfig::default()
            }),
            ..ConfigFile::default()
        };
        assert!(bad_grounder.validate().is_err());

        let bad_stt = ConfigFile {
            stt: Some(SttConfig {
                base_url: "not-a-url".into(),
                ..SttConfig::default()
            }),
            ..ConfigFile::default()
        };
        assert!(bad_stt.validate().is_err());
        Ok(())
    }

    #[test]
    fn auto_update_round_trips_in_toml_and_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_path = dir.path().join("config.toml");
        let cfg = ConfigFile {
            auto_update: Some(false),
            ..ConfigFile::default()
        };
        cfg.save_to_path(&toml_path)?;
        let reloaded = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(reloaded.auto_update, Some(false));

        let json_path = dir.path().join("session.json");
        std::fs::write(&json_path, r#"{"auto_update":true}"#)?;
        let parsed = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(parsed.auto_update, Some(true));
        Ok(())
    }

    #[test]
    fn unknown_top_level_fields_are_ignored_for_forward_and_backward_compatibility() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_path = dir.path().join("legacy.toml");
        std::fs::write(
            &toml_path,
            "bar_theme = \"dark\"\ndeprecated_flag = true\nfuture_table = { a = 1 }\n",
        )?;
        let parsed = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(parsed.bar_theme, Some(BarTheme::Dark));

        let json_path = dir.path().join("legacy.json");
        std::fs::write(
            &json_path,
            r#"{"keep_on_top":true,"launch_at_startup":false,"obsolete_key":"ignored"}"#,
        )?;
        let parsed_json = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(parsed_json.keep_on_top, Some(true));
        assert_eq!(parsed_json.launch_at_startup, Some(false));
        Ok(())
    }

    #[test]
    fn debug_redacts_license_key_and_save_encrypts_api_keys_at_rest() -> Result<()> {
        use crate::llm::{
            LlmConfig, SttConfig,
            config::{GrounderConfig, SttBackendKind},
        };

        let dir = tempfile::tempdir()?;
        let toml_path = dir.path().join("config.toml");

        let mut llm = LlmConfig::default();
        llm.apply_preset("openai");
        llm.api_key = "sk-live-secret-main-key-9999".into();
        let mut grounder = GrounderConfig::default();
        grounder.apply_preset("qwen");
        grounder.enabled = true;
        grounder.api_key = "sk-live-secret-grounder-8888".into();
        llm.grounder = Some(grounder);

        let stt = SttConfig {
            enabled: true,
            backend: SttBackendKind::OpenAiCompatible,
            preset: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            model: "whisper-1".into(),
            api_key: "sk-live-secret-stt-7777".into(),
            api_key_env: "OPENAI_API_KEY".into(),
            language: "zh".into(),
        };

        let cfg = ConfigFile {
            schema_version: Some(CURRENT_SCHEMA_VERSION),
            license_key: Some("LDIVE1.secret-holder-token.sig".into()),
            launch_at_startup: Some(true),
            keep_on_top: Some(false),
            llm: Some(llm),
            stt: Some(stt),
            ..ConfigFile::default()
        };

        let debug_str = format!("{cfg:?}");
        assert!(
            !debug_str.contains("secret-holder-token"),
            "Debug output must redact license_key: {debug_str}"
        );
        assert!(debug_str.contains("[REDACTED]"));

        cfg.save_to_path(&toml_path)?;
        let raw_on_disk = std::fs::read_to_string(&toml_path)?;
        #[cfg(windows)]
        {
            assert!(!raw_on_disk.contains("sk-live-secret-main-key-9999"));
            assert!(!raw_on_disk.contains("sk-live-secret-grounder-8888"));
            assert!(!raw_on_disk.contains("sk-live-secret-stt-7777"));
            assert!(raw_on_disk.contains(crate::secrets::DPAPI_PREFIX));
        }

        let loaded = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(loaded, cfg);

        // Plaintext legacy config on disk continues to load transparently.
        let plain_path = dir.path().join("plain.toml");
        std::fs::write(
            &plain_path,
            "[llm]\napi_key = \"sk-legacy-plain-123456\"\n[stt]\napi_key = \"sk-stt-plain-654321\"\n",
        )?;
        let plain_loaded = ConfigFile::load_from_path(&plain_path)?;
        assert_eq!(
            plain_loaded.llm.as_ref().unwrap().api_key,
            "sk-legacy-plain-123456"
        );
        assert_eq!(
            plain_loaded.stt.as_ref().unwrap().api_key,
            "sk-stt-plain-654321"
        );
        Ok(())
    }

    #[test]
    fn migrates_legacy_freefall_config_once_without_overwriting_existing_landdive_config()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old_dir = dir.path().join(LEGACY_CONFIG_DIR_NAME);
        let new_dir = dir.path().join(CONFIG_DIR_NAME);
        std::fs::create_dir_all(&old_dir)?;
        let old_toml = old_dir.join(CONFIG_TOML_NAME);
        std::fs::write(
            &old_toml,
            "bar_theme = \"dark\"\ncontext = \"migrated from freefall\"\n[llm]\napi_key = \"sk-migrated-key-1234\"\n",
        )?;

        let resolved = resolve_load_path_in(Some(dir.path()), None);
        let expected_new = new_dir.join(CONFIG_TOML_NAME);
        assert_eq!(resolved, Some(expected_new.clone()));
        assert!(expected_new.is_file());

        let loaded = ConfigFile::load_from_path(&expected_new)?;
        assert_eq!(loaded.bar_theme, Some(BarTheme::Dark));
        assert_eq!(loaded.context.as_deref(), Some("migrated from freefall"));
        assert_eq!(loaded.llm.unwrap().api_key, "sk-migrated-key-1234");

        // Subsequent calls must NOT overwrite changes in landdive/config.toml.
        std::fs::write(&expected_new, "context = \"updated in landdive\"\n")?;
        assert!(!migrate_legacy_config_in(dir.path())?);
        let reloaded = ConfigFile::load_from_path(&expected_new)?;
        assert_eq!(reloaded.context.as_deref(), Some("updated in landdive"));
        Ok(())
    }

    #[test]
    fn ios_view_rejects_unknown_values() {
        let err = ConfigFile::parse_str("ios_view = \"floating\"\n", Path::new("config.toml"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("floating"), "{err:#}");
    }
}
