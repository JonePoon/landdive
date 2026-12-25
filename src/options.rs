use std::env;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::{
    actions::Actions,
    audio_devices::{normalize_device_name, validate_device_name},
    config::{
        ConfigFile, DEFAULT_FPS, DEFAULT_REASONING_EFFORT, PlannerConfig, ReviewChange,
        default_config_dir, resolve_load_path_in, resolve_save_path_in,
    },
    llm::{
        AgentMode, LlmConfig, LlmProviderKind, SttConfig,
        config::{GrounderConfig, SttBackendKind, find_preset, find_stt_preset},
    },
};

pub const DEFAULT_WAKE_PHRASE: &str = "hey landdive";
pub const DEFAULT_STOP_PHRASE: &str = "stop landdive";
pub const DEFAULT_WAKE_THRESHOLD: f32 = 0.25;

#[derive(Clone, Debug, PartialEq)]
pub struct WakeConfig {
    pub enabled: bool,
    pub start_phrases: Vec<String>,
    pub stop_phrases: Vec<String>,
    pub threshold: f32,
    pub chimes: bool,
    pub model_dir: Option<PathBuf>,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_phrases: vec![DEFAULT_WAKE_PHRASE.to_owned()],
            stop_phrases: vec![DEFAULT_STOP_PHRASE.to_owned()],
            threshold: DEFAULT_WAKE_THRESHOLD,
            chimes: true,
            model_dir: None,
        }
    }
}

impl WakeConfig {
    pub fn primary_start_phrase(&self) -> &str {
        self.start_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_WAKE_PHRASE)
    }

    pub fn primary_stop_phrase(&self) -> &str {
        self.stop_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_STOP_PHRASE)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.threshold.is_finite() && (0.05..=0.95).contains(&self.threshold),
            "Use a wake-word threshold between 0.05 and 0.95"
        );
        ensure!(
            !self.start_phrases.is_empty() && self.start_phrases.len() <= 16,
            "Configure between 1 and 16 wake start phrases"
        );
        ensure!(
            self.stop_phrases.len() <= 16,
            "Configure at most 16 wake stop phrases"
        );
        for phrase in self.start_phrases.iter().chain(&self.stop_phrases) {
            let trimmed = phrase.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.len() <= 120
                    && !trimmed.chars().any(char::is_control),
                "Wake phrases must be non-empty single-line text up to 120 characters"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Sandbox,
    Linux,
    Windows,
    Android,
    Ios,
}

impl Mode {
    pub fn is_desktop(self) -> bool {
        matches!(self, Self::Linux | Self::Windows)
    }

    pub fn is_mobile(self) -> bool {
        matches!(self, Self::Android | Self::Ios)
    }
}

/// Which monitor(s) a desktop session shares (X11, Hyprland, or Umbriel on Linux, or Windows).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Monitors {
    /// The monitor focused when the session starts (primary monitor on Windows).
    #[default]
    Focused,
    /// The primary monitor (Windows; falls back to focused on Linux).
    Primary,
    /// Every active monitor, combined in its physical layout.
    All,
    /// A specific monitor selected by 1-based index, device/output name, or friendly name.
    Select(String),
}

impl Monitors {
    pub fn validate(&self) -> Result<()> {
        if let Self::Select(selector) = self {
            let trimmed = selector.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.chars().count() <= 128
                    && !trimmed.chars().any(char::is_control),
                "Monitor selector must be non-empty single-line text up to 128 characters"
            );
        }
        Ok(())
    }

    pub fn is_primary_or_focused(&self) -> bool {
        matches!(self, Self::Focused | Self::Primary)
    }
}

impl std::fmt::Display for Monitors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Focused => f.write_str("focused"),
            Self::Primary => f.write_str("primary"),
            Self::All => f.write_str("all"),
            Self::Select(name) => f.write_str(name),
        }
    }
}

impl std::str::FromStr for Monitors {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty()
                && trimmed.chars().count() <= 128
                && !trimmed.chars().any(char::is_control),
            "Monitor selector must be non-empty single-line text up to 128 characters"
        );
        if trimmed.eq_ignore_ascii_case("focused") {
            Ok(Self::Focused)
        } else if trimmed.eq_ignore_ascii_case("primary") {
            Ok(Self::Primary)
        } else if trimmed.eq_ignore_ascii_case("all") {
            Ok(Self::All)
        } else {
            Ok(Self::Select(trimmed.to_owned()))
        }
    }
}

impl Serialize for Monitors {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Monitors {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Rust,
    Chrome,
}

/// Where Landdive's drawings and replies appear when controlling an iPhone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum IosView {
    /// Draw over a live view of the phone in a window on this computer.
    #[default]
    Window,
    /// Show written replies in the bar and terminal, without drawings.
    Text,
}

/// Input transport for GNOME and KDE XDG Desktop Portal sessions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum PortalInputMode {
    /// Prefer EIS (libei) and reopen the portal session for D-Bus if EIS is unusable.
    #[default]
    Auto,
    /// Require EIS (libei).
    Eis,
    /// Use RemoteDesktop D-Bus Notify* calls without connecting to EIS.
    Dbus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BarTheme {
    #[default]
    Light,
    Dark,
}

#[derive(Clone, Debug, Parser)]
#[command(
    name = "landdive",
    version,
    about = "Landdive (LDive) — Windows-native multi-LLM visual desktop agent & click-through ink client"
)]
pub struct Options {
    /// Check local tools, display session, and account access without starting a session.
    #[arg(long, visible_alias = "doctor")]
    pub probe: bool,
    /// Sign in with ChatGPT (browser OAuth or device code) and verify credentials without starting a session.
    #[arg(long, conflicts_with_all = ["probe", "demo", "bar", "install_gnome_extension"])]
    pub login: bool,
    /// Use a named Freefall sign-in for this run, or 'default' for the original account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Snapshot the selection before starting any session or wake listener.
    #[arg(skip)]
    pub accounts: crate::auth::Accounts,
    /// Check GitHub Releases for a newer Freefall version without installing it.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context", "install_gnome_extension", "update"])]
    pub check_update: bool,
    /// Download, verify (SHA-256), and install the latest Freefall release.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context", "install_gnome_extension", "check_update"])]
    pub update: bool,
    /// Disable automatic background update checks in --bar (overrides config.toml).
    #[arg(long)]
    pub no_auto_update: bool,
    /// Enable cross-session local task memory recall & recording (overrides config.toml; default: off).
    #[arg(long, conflicts_with = "no_task_memory")]
    task_memory: bool,
    /// Disable cross-session local task memory (overrides config.toml).
    #[arg(long, conflicts_with = "task_memory")]
    no_task_memory: bool,
    /// Delete all stored cross-session task memory records and exit without starting a session.
    #[arg(
        long,
        conflicts_with_all = [
            "probe",
            "login",
            "demo",
            "bar",
            "ui",
            "interactive",
            "print_context",
            "install_gnome_extension",
            "check_update",
            "update",
            "mcp",
        ]
    )]
    pub reset_task_memory: bool,
    /// Install the optional GNOME Shell click-through overlay extension.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context"])]
    pub install_gnome_extension: bool,
    /// Run an offline click-through ink overlay demo without an account.
    #[arg(long)]
    pub demo: bool,
    /// 以 MCP JSON-RPC 2.0 over stdio 服务器运行，供 Claude Code / Codex / Cursor 等外部 Agent 安全调用本机桌面能力。
    #[arg(
        long,
        conflicts_with_all = [
            "probe",
            "login",
            "demo",
            "bar",
            "ui",
            "interactive",
            "print_context",
            "install_gnome_extension",
            "check_update",
            "update",
        ]
    )]
    pub mcp: bool,
    /// 启动多机器人工程 Crew 实时交互控制台（可用 --crew-goal 指定初始目标）。
    #[arg(
        long,
        help_heading = "Engineering Crew",
        conflicts_with_all = ["bar", "mcp", "probe", "login", "ui"]
    )]
    pub crew: bool,
    /// 离线列出已加载的 Crew 工程技能（poteto/mstack/治理技能）后退出，无需 LLM API Key。
    #[arg(long, help_heading = "Engineering Crew")]
    pub crew_skills: bool,
    /// 额外扫描工程技能的目录（可重复传入），指向包含各技能子目录的父目录。
    #[arg(long, value_name = "DIR", help_heading = "Engineering Crew")]
    pub crew_skill_dir: Vec<PathBuf>,
    /// Crew 工程工作区目录（默认当前工作目录）。
    #[arg(long, value_name = "DIR", help_heading = "Engineering Crew")]
    pub crew_workspace: Option<PathBuf>,
    /// Crew 初始工程目标（也可由 --prompt 或交互输入提供）。
    #[arg(long, value_name = "TEXT", help_heading = "Engineering Crew")]
    pub crew_goal: Option<String>,
    /// Launch the native floating bar. Use --transport chrome for a text-only Chromium peer.
    #[arg(long)]
    pub bar: bool,
    /// Color scheme for --bar (defaults to config.toml or light).
    #[arg(long, value_enum, requires = "bar")]
    bar_theme: Option<BarTheme>,
    /// Allow launching another --bar instance alongside an already-running one.
    #[arg(long)]
    pub allow_multiple: bool,
    /// WebRTC peer. Defaults to Rust or Chrome with --ui.
    #[arg(long, value_enum)]
    transport: Option<Transport>,
    /// Send instructions on stdin. /overlay off|on hides/shows ink. /clear erases ink. /quit or EOF disconnects.
    #[arg(long)]
    pub interactive: bool,
    /// Send the default system microphone (Rust: PulseAudio/PipeWire on Linux, WASAPI on Windows).
    /// On by default for native desktop sessions when capture is available.
    #[arg(long, conflicts_with_all = ["audio_input", "no_mic"])]
    mic: bool,
    /// Do not send the microphone (overrides config.toml).
    #[arg(long)]
    no_mic: bool,
    /// Microphone device name or PulseAudio/PipeWire source ID (use "default" for system default).
    #[arg(long, value_name = "DEVICE")]
    mic_device: Option<String>,
    /// Share the default desktop output (PulseAudio/PipeWire on Linux, WASAPI loopback on Windows).
    /// With --mic, use separate tracks or prioritize speech.
    #[cfg_attr(
        any(target_os = "linux", windows),
        arg(long, conflicts_with = "audio_input")
    )]
    #[cfg_attr(not(any(target_os = "linux", windows)), arg(skip))]
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    system_audio: bool,
    /// Send a 48 kHz mono PCM16 WAV once (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_input: Option<PathBuf>,
    /// Record incoming WebRTC audio to a new WAV (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_output: Option<PathBuf>,
    /// Play incoming WebRTC audio through the default speaker (Rust).
    #[arg(long)]
    play_audio: bool,
    /// Speaker device name or PulseAudio/PipeWire sink ID (use "default" for system default).
    #[arg(long, value_name = "DEVICE")]
    speaker_device: Option<String>,
    /// Read ink labels locally (eSpeak NG on Linux, Windows Speech API on Windows).
    #[arg(long)]
    speak_labels: bool,
    /// Listen locally on the microphone for a wake word (default: "hey freefall") to start
    /// sessions and a stop phrase (default: "stop freefall") to end them hands-free.
    #[arg(long, conflicts_with_all = ["no_wake_word", "audio_input"])]
    wake_word: bool,
    /// Disable always-listening wake-word mode (overrides config.toml / session.json).
    #[arg(long, conflicts_with = "wake_word")]
    no_wake_word: bool,
    /// Spoken phrase(s) that start a session when wake-word mode is active (repeatable).
    #[arg(long, value_name = "PHRASE")]
    wake_phrase: Vec<String>,
    /// Spoken phrase(s) that immediately stop an active session locally (repeatable).
    #[arg(long, value_name = "PHRASE")]
    stop_phrase: Vec<String>,
    /// Detection threshold (0.05..=0.95) for local wake/stop-word spotting (default: 0.25).
    #[arg(long, value_name = "SCORE")]
    wake_threshold: Option<f32>,
    /// Directory containing the offline Zipformer KWS ONNX model files.
    #[arg(long, value_name = "DIR")]
    wake_model_dir: Option<PathBuf>,
    /// Disable local audio chimes when wake-word triggers start, connect, or stop a session.
    #[arg(long)]
    no_wake_chimes: bool,
    /// Capture target.
    #[arg(long, value_enum, default_value = "sandbox")]
    pub mode: Mode,
    /// WebDriverAgent HTTP base URL for --mode ios (default: $LANDDIVE_IOS_WDA_URL / $FREEFALL_IOS_WDA_URL, ios_wda_url in config.toml, or http://127.0.0.1:8100).
    #[arg(long, value_name = "URL")]
    pub ios_wda_url: Option<String>,
    /// Optional WebDriverAgent MJPEG stream URL for --mode ios (defaults to port 9100 when --ios-wda-url uses port 8100; pass "off" to force /screenshot).
    #[arg(long, value_name = "URL")]
    pub ios_mjpeg_url: Option<String>,
    /// Where drawings and replies appear in --mode ios (default: window).
    #[arg(long, value_enum, value_name = "VIEW")]
    ios_view: Option<IosView>,
    /// Internal: show phone frames from stdin.
    #[arg(long, hide = true)]
    pub mirror_window: bool,
    /// Initial instruction. Without options freefall runs a two-click sandbox task.
    #[arg(long)]
    prompt: Option<String>,
    /// Extra session instructions, separate from the initial user message.
    #[arg(long, value_name = "TEXT")]
    context: Option<String>,
    /// Show the session instructions locally without signaling or sending input.
    #[arg(long, conflicts_with_all = ["login", "probe", "demo"])]
    pub print_context: bool,
    /// Share described Hyprland Super shortcuts in session context (default on Hyprland).
    #[arg(long, conflicts_with = "no_hyprland_bindings")]
    hyprland_bindings: bool,
    /// Disable sharing described Hyprland Super shortcuts in session context.
    #[arg(long, conflicts_with = "hyprland_bindings")]
    no_hyprland_bindings: bool,
    /// Portal input transport on GNOME and KDE Wayland (default: auto).
    #[arg(long, value_enum, value_name = "TRANSPORT")]
    portal_input: Option<PortalInputMode>,
    /// List active displays (X11 connectors on Linux, monitors on Windows) and exit without starting a session.
    #[cfg(any(target_os = "linux", windows))]
    #[arg(long)]
    pub list_displays: bool,
    #[cfg(target_os = "linux")]
    #[arg(skip)]
    pub(crate) replies:
        Option<tokio::sync::watch::Sender<crate::x11_overlay::replies::Preferences>>,
    /// Monitors to share on X11, Hyprland, Umbriel, or Windows: `focused`, `primary`, `all`, or a monitor name/index.
    #[arg(long, value_name = "WHICH", visible_alias = "display")]
    monitors: Option<Monitors>,
    /// Read settings from TOML or JSON instead of $XDG_CONFIG_HOME/freefall/config.toml (fallback: session.json).
    #[arg(long, visible_alias = "config", value_name = "FILE")]
    pub session_config: Option<PathBuf>,
    #[arg(skip)]
    pub(crate) actions: Actions,
    #[arg(skip)]
    pub loaded_config: ConfigFile,
    #[arg(skip)]
    pub loaded_config_path: Option<PathBuf>,
    #[arg(skip)]
    config_dir_override: Option<Option<PathBuf>>,
    #[arg(skip)]
    session_mic: Option<bool>,
    #[arg(skip)]
    session_system_audio: Option<bool>,
    #[arg(skip)]
    session_overlay: Option<bool>,
    #[arg(skip)]
    session_hyprland_bindings: Option<bool>,
    #[arg(skip)]
    session_monitors: Option<Monitors>,
    #[arg(skip)]
    session_context: Option<String>,
    #[arg(skip)]
    session_llm: Option<LlmConfig>,
    #[arg(skip)]
    session_stt: Option<SttConfig>,
    /// Send an additional instruction on reaching the second sandbox button.
    #[arg(long, default_value = "")]
    pub steer_on_step2: String,
    /// Model reasoning effort (defaults to config.toml or low).
    #[arg(long, value_parser = ["none", "xlow", "low", "medium", "high", "xhigh"])]
    reasoning_effort: Option<String>,
    /// Screen captures per second, up to 30 (defaults to config.toml or 10).
    #[arg(long)]
    fps: Option<f64>,
    /// Session limit in seconds. Defaults to 35, unlimited with --ui.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
    /// Disconnect after this many seconds of inactivity in --bar. Disabled by default.
    #[arg(long, requires = "bar", value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) idle_timeout: Option<u32>,
    /// Loopback port for the browser peer. Zero selects an available port.
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    /// Keep the local control page available between sessions.
    #[arg(long)]
    pub ui: bool,
    /// Connect immediately when the control bar or control page opens.
    #[arg(long)]
    auto_connect: bool,
    /// Disable the transparent click-through annotation layer.
    #[arg(long)]
    no_overlay: bool,
    /// Reveal reply text progressively on Wayland layer-shell overlays.
    #[arg(long, conflicts_with = "no_typewriter")]
    typewriter: bool,
    /// Show replies immediately, overriding the typewriter setting.
    #[arg(long, conflicts_with = "typewriter")]
    no_typewriter: bool,
    /// Append private session events to a JSONL file.
    #[arg(long, value_name = "FILE")]
    pub trace: Option<PathBuf>,
    /// Send typed goals to a parent Codex model that directs Skydive (metered, audio off by default).
    #[arg(
        long,
        help_heading = "Advanced planning",
        conflicts_with = "no_planner"
    )]
    planner: bool,
    /// Disable the planner, overriding config.toml.
    #[arg(long, help_heading = "Advanced planning")]
    no_planner: bool,
    /// Vision model for the planner (default: gpt-6.3-astra).
    #[arg(long, help_heading = "Advanced planning", value_name = "MODEL")]
    planner_model: Option<String>,
    /// Reasoning effort for planner turns (default: low). Supported values depend on the model.
    #[arg(long, help_heading = "Advanced planning", value_name = "EFFORT")]
    planner_reasoning_effort: Option<String>,
    /// Codex service tier for planner turns: `fast` for priority processing (more quota), or `default`.
    #[arg(long, help_heading = "Advanced planning", value_name = "TIER")]
    planner_service_tier: Option<String>,
    /// Seconds between routine planner reviews (5..=3600, default: 15).
    #[arg(long, help_heading = "Advanced planning", value_name = "SECONDS")]
    planner_interval: Option<u64>,
    /// Allow Skydive reports to bring the next review forward to 5 seconds (default: true).
    #[arg(long, help_heading = "Advanced planning", value_name = "BOOL")]
    planner_review_on_report: Option<bool>,
    /// Persistent instructions included with every parent turn, separate from Skydive's context.
    #[arg(
        long,
        visible_alias = "planner-meta-prompt",
        help_heading = "Advanced planning",
        value_name = "TEXT"
    )]
    planner_instructions: Option<String>,
    /// LLM protocol or vendor alias (openai-compatible, anthropic, gemini, skydive, deepseek, qwen, claude, ollama, openrouter...).
    #[arg(long, help_heading = "LLM & Agent", value_name = "PROVIDER")]
    provider: Option<String>,
    /// Built-in LLM provider preset (openai, deepseek, qwen, glm, siliconflow, openrouter, anthropic, gemini, ollama, lmstudio, custom, skydive).
    #[arg(long, help_heading = "LLM & Agent", value_name = "PRESET")]
    llm_preset: Option<String>,
    /// Override the LLM API base URL.
    #[arg(long, help_heading = "LLM & Agent", value_name = "URL")]
    llm_base_url: Option<String>,
    /// Override the LLM vision model name.
    #[arg(long, help_heading = "LLM & Agent", value_name = "MODEL")]
    llm_model: Option<String>,
    /// Override the LLM API key directly (prefer --llm-api-key-env or environment variables).
    #[arg(long, help_heading = "LLM & Agent", value_name = "KEY")]
    llm_api_key: Option<String>,
    /// Environment variable name holding the LLM API key.
    #[arg(long, help_heading = "LLM & Agent", value_name = "ENV")]
    llm_api_key_env: Option<String>,
    /// Override LLM reasoning effort (none, xlow, low, medium, high, xhigh; empty uses model default).
    #[arg(long, help_heading = "LLM & Agent", value_name = "EFFORT")]
    llm_reasoning_effort: Option<String>,
    /// Override LLM service tier (`default`, `fast` for priority, `priority`, or `flex`).
    #[arg(long, help_heading = "LLM & Agent", value_name = "TIER")]
    llm_service_tier: Option<String>,
    /// Desktop agent execution mode: drive, guide, or dry-run.
    #[arg(long, value_enum, help_heading = "LLM & Agent", value_name = "MODE")]
    agent_mode: Option<AgentMode>,
    /// Disable Windows UI Automation (UIA) control-tree perception.
    #[arg(long, help_heading = "LLM & Agent")]
    no_uia: bool,
    /// Disable local zero-model instant command fast path.
    #[arg(long, help_heading = "LLM & Agent")]
    no_instant: bool,
    /// Override optional dual-model vision grounder API base URL (enables grounder).
    #[arg(long, help_heading = "LLM & Agent", value_name = "URL")]
    grounder_base_url: Option<String>,
    /// Override optional dual-model vision grounder model name (enables grounder).
    #[arg(long, help_heading = "LLM & Agent", value_name = "MODEL")]
    grounder_model: Option<String>,
    /// Override optional dual-model vision grounder API key (enables grounder).
    #[arg(long, help_heading = "LLM & Agent", value_name = "KEY")]
    grounder_api_key: Option<String>,
    /// Maximum visual agent loop steps per task (0 = unlimited / model decides, or 1..=2000).
    #[arg(long, help_heading = "LLM & Agent", value_name = "N")]
    max_steps: Option<u32>,
    /// Disable confirmation prompts before dangerous actions.
    #[arg(long, help_heading = "LLM & Agent")]
    no_confirm_dangerous: bool,
    /// Enable low-latency real-time game mode (skip UIA, 2-frame visual trail, pixel grid, combo actions).
    #[arg(long, help_heading = "LLM & Agent")]
    game_mode: bool,
    /// Overlay lightweight cyan pixel coordinate grid on screenshots sent to the model.
    #[arg(long, help_heading = "LLM & Agent")]
    coordinate_grid: bool,
    /// Live screen-share frame push rate in FPS (0.2..=5.0) for Gemini Live streaming.
    #[arg(long, help_heading = "LLM & Agent", value_name = "FPS")]
    stream_fps: Option<f32>,
    /// Zero-model local frame-diff threshold (0.0..=0.5; 0 disables static-frame skipping).
    #[arg(long, help_heading = "LLM & Agent", value_name = "RATIO")]
    frame_diff: Option<f32>,
    /// Speech-to-Text execution backend: windows-native (free offline) or openai-compatible.
    #[arg(long, value_enum, help_heading = "Speech-to-Text", value_name = "BACKEND")]
    stt_backend: Option<SttBackendKind>,
    /// Built-in Speech-to-Text preset (windows-native, whisper-local, siliconflow, groq, openai).
    #[arg(long, help_heading = "Speech-to-Text", value_name = "PRESET")]
    stt_preset: Option<String>,
    /// Override Speech-to-Text (Whisper-compatible) API base URL.
    #[arg(long, help_heading = "Speech-to-Text", value_name = "URL")]
    stt_base_url: Option<String>,
    /// Override Speech-to-Text model name.
    #[arg(long, help_heading = "Speech-to-Text", value_name = "MODEL")]
    stt_model: Option<String>,
    /// Override Speech-to-Text API key directly.
    #[arg(long, help_heading = "Speech-to-Text", value_name = "KEY")]
    stt_api_key: Option<String>,
    /// Override Speech-to-Text language hint (e.g. zh, en).
    #[arg(long, help_heading = "Speech-to-Text", value_name = "LANG")]
    stt_language: Option<String>,
}

impl Options {
    fn native_audio_ok(&self) -> bool {
        self.transport() == Transport::Rust && self.audio_input.is_none()
    }

    pub fn planner_enabled(&self) -> bool {
        let enabled = self.planner
            || self
                .loaded_config
                .planner
                .as_ref()
                .is_some_and(|p| p.enabled);
        // The built-in sandbox demo supplies its own implicit prompt.
        let accepts_text = self.bar
            || self.ui
            || self.interactive
            || self.print_context
            || self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty());
        enabled && !self.no_planner && accepts_text
    }

    pub fn planner_config(&self) -> PlannerConfig {
        let mut config = self.loaded_config.planner.clone().unwrap_or_default();
        config.enabled = self.planner_enabled();
        if let Some(model) = &self.planner_model {
            config.model.clone_from(model);
        }
        if let Some(effort) = &self.planner_reasoning_effort {
            config.reasoning_effort.clone_from(effort);
        }
        if let Some(tier) = &self.planner_service_tier {
            config.service_tier = if tier == "default" {
                String::new()
            } else {
                tier.clone()
            };
        }
        if let Some(interval) = self.planner_interval {
            config.interval_seconds = interval;
        }
        if let Some(enabled) = self.planner_review_on_report {
            config.review_on_report = enabled;
        }
        if let Some(instructions) = &self.planner_instructions {
            config.instructions.clone_from(instructions);
        }
        config
    }

    pub(crate) fn planner_text_only(&self) -> bool {
        self.planner_enabled()
            && !self
                .loaded_config
                .planner
                .as_ref()
                .is_some_and(|p| p.use_audio_settings)
    }

    pub(crate) fn browser_mic(&self) -> bool {
        self.ui
            && !self.no_mic
            && !self.planner_text_only()
            && self.loaded_config.mic.unwrap_or(true)
    }

    pub(crate) fn has_local_actions(&self) -> bool {
        self.mode.is_desktop() && !self.actions.is_empty()
    }

    pub fn mic(&self) -> bool {
        if let Some(enabled) = self.session_mic {
            return enabled;
        }
        if let Some(enabled) = self.configured_mic() {
            return enabled;
        }
        self.native_audio_ok() && !self.demo() && default_mic_available()
    }

    fn configured_mic(&self) -> Option<bool> {
        if self.mic {
            Some(true)
        } else if self.no_mic || self.planner_text_only() {
            Some(false)
        } else if self.native_audio_ok() {
            self.loaded_config.mic
        } else {
            Some(false)
        }
    }

    pub fn set_mic(&mut self, enabled: bool) {
        self.session_mic = Some(enabled);
    }

    pub fn mic_device(&self) -> Option<String> {
        match self.mic_device.as_deref() {
            Some(cli) => normalize_device_name(Some(cli)),
            None => normalize_device_name(self.loaded_config.mic_device.as_deref()),
        }
    }

    pub fn speaker_device(&self) -> Option<String> {
        match self.speaker_device.as_deref() {
            Some(cli) => normalize_device_name(Some(cli)),
            None => normalize_device_name(self.loaded_config.speaker_device.as_deref()),
        }
    }

    pub fn system_audio(&self) -> bool {
        if let Some(enabled) = self.session_system_audio {
            return enabled;
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            if self.system_audio {
                true
            } else {
                self.native_audio_ok()
                    && self.mode.is_desktop()
                    && !self.planner_text_only()
                    && self.loaded_config.system_audio.unwrap_or(false)
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = self;
            false
        }
    }

    pub fn set_system_audio(&mut self, enabled: bool) {
        self.session_system_audio = Some(enabled);
    }

    pub fn play_audio(&self) -> bool {
        if self.play_audio {
            true
        } else {
            self.native_audio_ok() && self.loaded_config.play_audio.unwrap_or(false)
        }
    }

    pub fn speak_labels(&self) -> bool {
        self.speak_labels || self.loaded_config.speak_labels.unwrap_or(false)
    }

    pub fn auto_connect(&self) -> bool {
        self.auto_connect || self.loaded_config.auto_connect.unwrap_or(false)
    }

    pub fn overlay(&self) -> bool {
        if let Some(enabled) = self.session_overlay {
            return enabled;
        }
        if self.no_overlay {
            false
        } else {
            self.loaded_config.overlay.unwrap_or(true)
        }
    }

    pub fn no_overlay(&self) -> bool {
        !self.overlay()
    }

    pub fn set_overlay(&mut self, enabled: bool) {
        self.session_overlay = Some(enabled);
    }

    pub fn share_hyprland_bindings(&self) -> bool {
        if let Some(enabled) = self.session_hyprland_bindings {
            return enabled;
        }
        if self.no_hyprland_bindings {
            false
        } else if self.hyprland_bindings {
            true
        } else {
            self.loaded_config.hyprland_bindings.unwrap_or(true)
        }
    }

    pub fn monitors(&self) -> Monitors {
        self.session_monitors
            .clone()
            .or_else(|| self.monitors.clone())
            .or_else(|| self.loaded_config.monitors.clone())
            .unwrap_or_default()
    }

    pub fn set_monitors(&mut self, monitors: Monitors) {
        self.session_monitors = Some(monitors);
    }

    pub fn set_share_hyprland_bindings(&mut self, enabled: bool) {
        self.session_hyprland_bindings = Some(enabled);
    }

    pub fn ios_view(&self) -> IosView {
        self.ios_view
            .or(self.loaded_config.ios_view)
            .unwrap_or_default()
    }

    pub(crate) fn ios_text_only(&self) -> bool {
        self.mode == Mode::Ios && self.ios_view() == IosView::Text
    }

    /// Resolved WebDriverAgent base URL (`--ios-wda-url` > `LANDDIVE_IOS_WDA_URL` > `FREEFALL_IOS_WDA_URL` > `config.toml`).
    pub fn ios_wda_url(&self) -> Option<String> {
        let non_empty = |s: &str| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        self.ios_wda_url
            .as_deref()
            .and_then(non_empty)
            .or_else(|| {
                env::var("LANDDIVE_IOS_WDA_URL")
                    .ok()
                    .as_deref()
                    .and_then(non_empty)
            })
            .or_else(|| {
                env::var("FREEFALL_IOS_WDA_URL")
                    .ok()
                    .as_deref()
                    .and_then(non_empty)
            })
            .or_else(|| self.loaded_config.ios_wda_url.as_deref().and_then(non_empty))
    }

    /// Resolved WebDriverAgent MJPEG stream URL (`--ios-mjpeg-url` > `config.toml`).
    pub fn ios_mjpeg_url(&self) -> Option<String> {
        let non_empty = |s: &str| {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        self.ios_mjpeg_url
            .as_deref()
            .and_then(non_empty)
            .or_else(|| {
                self.loaded_config
                    .ios_mjpeg_url
                    .as_deref()
                    .and_then(non_empty)
            })
    }

    pub fn portal_input(&self) -> PortalInputMode {
        self.portal_input
            .or(self.loaded_config.portal_input)
            .unwrap_or_default()
    }

    pub fn typewriter_enabled(&self) -> bool {
        !self.no_typewriter && (self.typewriter || self.loaded_config.typewriter.unwrap_or(false))
    }

    pub fn wake_word_enabled(&self) -> bool {
        if self.no_wake_word {
            false
        } else if self.wake_word {
            true
        } else if self.planner_text_only()
            || self.ui
            || self.interactive
            || self.audio_input.is_some()
            || self.transport() == Transport::Chrome
            || self.demo
            || self.mcp
            || self.probe
            || self.login
            || self.install_gnome_extension
            || self.check_update
            || self.update
            || self.reset_task_memory
        {
            false
        } else {
            self.loaded_config.resolved_wake_config().enabled
        }
    }

    pub fn wake_config(&self) -> WakeConfig {
        let mut cfg = self.loaded_config.resolved_wake_config();
        cfg.enabled = self.wake_word_enabled();
        if !self.wake_phrase.is_empty() {
            cfg.start_phrases = self
                .wake_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if !self.stop_phrase.is_empty() {
            cfg.stop_phrases = self
                .stop_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if let Some(threshold) = self.wake_threshold {
            cfg.threshold = threshold;
        }
        if let Some(dir) = &self.wake_model_dir {
            cfg.model_dir = Some(dir.clone());
        }
        if self.no_wake_chimes {
            cfg.chimes = false;
        }
        cfg
    }

    pub fn bar_theme(&self) -> BarTheme {
        self.bar_theme
            .or(self.loaded_config.bar_theme)
            .unwrap_or_default()
    }

    pub fn close_to_tray(&self) -> bool {
        self.loaded_config.close_to_tray.unwrap_or(false)
    }

    pub fn auto_update(&self) -> bool {
        if self.no_auto_update || crate::update::env_disables_auto_update() {
            false
        } else {
            self.loaded_config
                .auto_update
                .unwrap_or(crate::config::DEFAULT_AUTO_UPDATE)
        }
    }

    /// Whether cross-session local task memory recall & recording is enabled
    /// (`--no-task-memory` overrides `--task-memory` and `config.toml`; defaults to `false`).
    pub fn task_memory_enabled(&self) -> bool {
        if self.no_task_memory || self.demo || self.reset_task_memory {
            false
        } else {
            self.task_memory || self.loaded_config.task_memory.unwrap_or(false)
        }
    }

    pub fn reasoning_effort(&self) -> &str {
        self.reasoning_effort
            .as_deref()
            .or(self.loaded_config.reasoning_effort.as_deref())
            .unwrap_or(DEFAULT_REASONING_EFFORT)
    }

    pub fn fps(&self) -> f64 {
        self.fps.or(self.loaded_config.fps).unwrap_or(DEFAULT_FPS)
    }

    pub fn timeout_secs(&self) -> Option<f64> {
        self.timeout.or(self.loaded_config.timeout)
    }

    pub fn context(&self) -> Option<&str> {
        self.context
            .as_deref()
            .or(self.loaded_config.context.as_deref())
    }

    pub fn session_context(&self) -> Option<&str> {
        self.session_context
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn set_session_context(&mut self, context: Option<String>) {
        self.session_context = context
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    /// Resolve effective multi-LLM configuration (defaults -> config.toml -> preset -> CLI overrides).
    pub fn llm_config(&self) -> LlmConfig {
        if let Some(llm) = &self.session_llm {
            return llm.clone();
        }
        let mut cfg = self.loaded_config.llm.clone().unwrap_or_default();
        if let Some(preset) = self.llm_preset.as_deref() {
            cfg.apply_preset(preset);
        }
        if let Some(raw_provider) = self.provider.as_deref() {
            if self.llm_preset.is_none()
                && let Some(preset) = find_preset(raw_provider)
            {
                if !cfg.preset.eq_ignore_ascii_case(preset.id) || cfg.provider != preset.kind {
                    cfg.apply_preset(preset.id);
                }
            } else if let Some(kind) = LlmProviderKind::parse_loose(raw_provider) {
                cfg.set_provider(kind);
            }
        }
        if let Some(url) = &self.llm_base_url {
            cfg.base_url.clone_from(url);
            if let Some(preset) = find_preset(&cfg.preset)
                && !preset.base_url.eq_ignore_ascii_case(url.trim())
                && cfg.provider == LlmProviderKind::OpenAiCompatible
            {
                cfg.preset = "custom".to_owned();
            }
        }
        if let Some(model) = &self.llm_model {
            cfg.model.clone_from(model);
        }
        if let Some(key) = &self.llm_api_key {
            cfg.api_key.clone_from(key);
        }
        if let Some(env_name) = &self.llm_api_key_env {
            cfg.api_key_env.clone_from(env_name);
        }
        if let Some(mode) = self.agent_mode {
            cfg.agent_mode = mode;
        }
        if self.no_uia {
            cfg.uia_enabled = false;
        }
        if self.no_instant {
            cfg.instant_commands = false;
        }
        if self.grounder_base_url.is_some()
            || self.grounder_model.is_some()
            || self.grounder_api_key.is_some()
        {
            let grounder = cfg.grounder.get_or_insert_with(GrounderConfig::default);
            grounder.enabled = true;
            if let Some(url) = &self.grounder_base_url {
                grounder.base_url.clone_from(url);
                if let Some(preset) = find_preset(&grounder.preset)
                    && !preset.base_url.eq_ignore_ascii_case(url.trim())
                    && grounder.provider == LlmProviderKind::OpenAiCompatible
                {
                    grounder.preset = "custom".to_owned();
                }
            }
            if let Some(model) = &self.grounder_model {
                grounder.model.clone_from(model);
            }
            if let Some(key) = &self.grounder_api_key {
                grounder.api_key.clone_from(key);
            }
        }
        if let Some(steps) = self.max_steps {
            cfg.max_steps = steps;
        }
        if self.no_confirm_dangerous {
            cfg.confirm_dangerous = false;
        }
        if self.game_mode {
            cfg.realtime_game_mode = true;
        }
        if self.coordinate_grid {
            cfg.coordinate_grid = true;
        }
        if let Some(fps) = self.stream_fps {
            cfg.stream_fps = fps;
        }
        if let Some(diff) = self.frame_diff {
            cfg.frame_diff_threshold = diff;
        }
        if let Some(effort) = &self.llm_reasoning_effort {
            cfg.reasoning_effort = effort.trim().to_owned();
        }
        if let Some(tier) = &self.llm_service_tier {
            let trimmed = tier.trim();
            cfg.service_tier = if trimmed == "default" {
                String::new()
            } else {
                trimmed.to_owned()
            };
        }
        cfg
    }

    /// Resolve effective Speech-to-Text configuration (defaults -> config.toml -> CLI overrides).
    pub fn stt_config(&self) -> SttConfig {
        if let Some(stt) = &self.session_stt {
            return stt.clone();
        }
        let mut cfg = self.loaded_config.stt.clone().unwrap_or_default();
        if let Some(preset) = self.stt_preset.as_deref() {
            cfg.apply_preset(preset);
            cfg.enabled = true;
        }
        if let Some(backend) = self.stt_backend {
            cfg.backend = backend;
            cfg.enabled = true;
            if backend == SttBackendKind::WindowsNative {
                cfg.preset = "windows-native".to_owned();
            } else if cfg.preset.eq_ignore_ascii_case("windows-native") {
                cfg.preset = "openai".to_owned();
                if cfg.base_url.trim().is_empty() {
                    cfg.base_url = "https://api.openai.com/v1".to_owned();
                }
                if cfg.model.trim().is_empty() || cfg.model == "system-speech" {
                    cfg.model = "whisper-1".to_owned();
                }
            }
        }
        if let Some(url) = &self.stt_base_url {
            cfg.base_url.clone_from(url);
            cfg.enabled = true;
            if self.stt_backend.is_none() {
                cfg.backend = SttBackendKind::OpenAiCompatible;
            }
        }
        if let Some(model) = &self.stt_model {
            cfg.model.clone_from(model);
            cfg.enabled = true;
        }
        if let Some(key) = &self.stt_api_key {
            cfg.api_key.clone_from(key);
            cfg.enabled = true;
            if self.stt_backend.is_none() {
                cfg.backend = SttBackendKind::OpenAiCompatible;
            }
        }
        if let Some(lang) = &self.stt_language {
            cfg.language.clone_from(lang);
        }
        cfg
    }

    /// True when the active LLM backend uses the native multi-LLM vision agent instead of Skydive WebRTC.
    pub fn uses_custom_llm(&self) -> bool {
        !self.llm_config().is_skydive()
    }

    /// Inject explicit panel LLM & STT configuration before starting a session (used by `--bar`).
    pub fn with_llm_config(&mut self, llm: LlmConfig, stt: SttConfig) {
        self.session_llm = Some(llm);
        self.session_stt = Some(stt);
    }

    pub fn has_explicit_prompt(&self) -> bool {
        self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    /// CLI flag names currently overriding persistent config values for this process.
    pub fn cli_config_override_flags(&self) -> Vec<&'static str> {
        [
            (self.bar_theme.is_some(), "--bar-theme"),
            (self.mic, "--mic"),
            (self.no_mic, "--no-mic"),
            (self.mic_device.is_some(), "--mic-device"),
            #[cfg(any(target_os = "linux", windows))]
            (self.system_audio, "--system-audio"),
            (self.no_overlay, "--no-overlay"),
            (self.hyprland_bindings, "--hyprland-bindings"),
            (self.no_hyprland_bindings, "--no-hyprland-bindings"),
            (self.portal_input.is_some(), "--portal-input"),
            (self.ios_wda_url.is_some(), "--ios-wda-url"),
            (self.ios_mjpeg_url.is_some(), "--ios-mjpeg-url"),
            (self.ios_view.is_some(), "--ios-view"),
            (self.monitors.is_some(), "--monitors"),
            (self.typewriter, "--typewriter"),
            (self.no_typewriter, "--no-typewriter"),
            (self.auto_connect, "--auto-connect"),
            (self.play_audio, "--play-audio"),
            (self.speaker_device.is_some(), "--speaker-device"),
            (self.speak_labels, "--speak-labels"),
            (self.task_memory, "--task-memory"),
            (self.no_task_memory, "--no-task-memory"),
            (self.reasoning_effort.is_some(), "--reasoning-effort"),
            (self.fps.is_some(), "--fps"),
            (self.timeout.is_some(), "--timeout"),
            (self.context.is_some(), "--context"),
            (self.planner, "--planner"),
            (self.no_planner, "--no-planner"),
            (self.planner_model.is_some(), "--planner-model"),
            (
                self.planner_reasoning_effort.is_some(),
                "--planner-reasoning-effort",
            ),
            (
                self.planner_service_tier.is_some(),
                "--planner-service-tier",
            ),
            (self.planner_interval.is_some(), "--planner-interval"),
            (
                self.planner_review_on_report.is_some(),
                "--planner-review-on-report",
            ),
            (
                self.planner_instructions.is_some(),
                "--planner-instructions",
            ),
            (self.wake_word, "--wake-word"),
            (self.no_wake_word, "--no-wake-word"),
            (!self.wake_phrase.is_empty(), "--wake-phrase"),
            (!self.stop_phrase.is_empty(), "--stop-phrase"),
            (self.wake_threshold.is_some(), "--wake-threshold"),
            (self.wake_model_dir.is_some(), "--wake-model-dir"),
            (self.no_wake_chimes, "--no-wake-chimes"),
            (self.provider.is_some(), "--provider"),
            (self.llm_preset.is_some(), "--llm-preset"),
            (self.llm_base_url.is_some(), "--llm-base-url"),
            (self.llm_model.is_some(), "--llm-model"),
            (self.llm_api_key.is_some(), "--llm-api-key"),
            (self.llm_api_key_env.is_some(), "--llm-api-key-env"),
            (
                self.llm_reasoning_effort.is_some(),
                "--llm-reasoning-effort",
            ),
            (self.llm_service_tier.is_some(), "--llm-service-tier"),
            (self.agent_mode.is_some(), "--agent-mode"),
            (self.no_uia, "--no-uia"),
            (self.no_instant, "--no-instant"),
            (self.grounder_base_url.is_some(), "--grounder-base-url"),
            (self.grounder_model.is_some(), "--grounder-model"),
            (self.grounder_api_key.is_some(), "--grounder-api-key"),
            (self.max_steps.is_some(), "--max-steps"),
            (self.no_confirm_dangerous, "--no-confirm-dangerous"),
            (self.game_mode, "--game-mode"),
            (self.coordinate_grid, "--coordinate-grid"),
            (self.stream_fps.is_some(), "--stream-fps"),
            (self.frame_diff.is_some(), "--frame-diff"),
            (self.stt_backend.is_some(), "--stt-backend"),
            (self.stt_preset.is_some(), "--stt-preset"),
            (self.stt_base_url.is_some(), "--stt-base-url"),
            (self.stt_model.is_some(), "--stt-model"),
            (self.stt_api_key.is_some(), "--stt-api-key"),
            (self.stt_language.is_some(), "--stt-language"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect()
    }

    fn effective_config_dir(&self) -> Option<PathBuf> {
        match &self.config_dir_override {
            Some(dir) => dir.clone(),
            None => default_config_dir(),
        }
    }

    pub fn save_config_path(&self) -> Result<PathBuf> {
        let dir = self.effective_config_dir();
        resolve_save_path_in(dir.as_deref(), self.session_config.as_deref())
    }

    pub fn resolve_reload_path(&self) -> Option<PathBuf> {
        let dir = self.effective_config_dir();
        resolve_load_path_in(dir.as_deref(), self.session_config.as_deref())
    }

    pub(crate) fn save_review_change(&self, change: ReviewChange) -> Result<()> {
        let mut saved = self
            .resolve_reload_path()
            .map(|path| ConfigFile::load_from_path(&path))
            .transpose()?
            .unwrap_or_default();
        saved
            .planner
            .get_or_insert_default()
            .apply_review_change(change)?;
        saved.save_to_path(&self.save_config_path()?)
    }

    pub fn load_session_config(&mut self) -> Result<()> {
        let dir = default_config_dir();
        self.load_session_config_from(dir.as_deref())
    }

    pub fn load_session_config_in(&mut self, config_dir: Option<&Path>) -> Result<()> {
        self.config_dir_override = Some(config_dir.map(Path::to_path_buf));
        self.load_session_config_from(config_dir)
    }

    fn load_session_config_from(&mut self, config_dir: Option<&Path>) -> Result<()> {
        if self.login
            || self.install_gnome_extension
            || self.check_update
            || self.update
            || self.reset_task_memory
        {
            return Ok(());
        }
        let Some(path) = resolve_load_path_in(config_dir, self.session_config.as_deref()) else {
            return Ok(());
        };
        let config = match ConfigFile::load_from_path(&path) {
            Ok(config) => config,
            Err(_) if self.probe && self.session_config.is_none() => return Ok(()),
            Err(err) => return Err(err),
        };
        if self.demo {
            self.loaded_config.typewriter = config.typewriter;
            return Ok(());
        }
        self.loaded_config_path = Some(path);
        self.apply_config(&config);
        Ok(())
    }

    /// Apply a freshly edited `ConfigFile` onto live options (e.g. from `--bar` Settings).
    /// Explicit CLI flags retain precedence over `cfg`.
    pub fn apply_config(&mut self, cfg: &ConfigFile) {
        self.loaded_config = cfg.clone();
        self.actions = cfg.actions.clone();
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(raw) = self.provider.as_deref() {
            ensure!(
                LlmProviderKind::parse_loose(raw).is_some() || find_preset(raw).is_some(),
                "Unknown --provider `{raw}` (expected openai-compatible, anthropic, gemini, skydive, or a supported vendor alias)"
            );
        }
        if let Some(preset) = self.llm_preset.as_deref() {
            ensure!(
                find_preset(preset).is_some(),
                "Unknown --llm-preset `{preset}`"
            );
        }
        if let Some(preset) = self.stt_preset.as_deref() {
            ensure!(
                find_stt_preset(preset).is_some(),
                "Unknown --stt-preset `{preset}`"
            );
        }
        self.llm_config().validate()?;
        self.stt_config().validate()?;
        self.planner_config().validate()?;
        ensure!(
            !self.planner || self.planner_enabled(),
            "--planner needs a typed goal via --prompt, --bar, --interactive or --ui"
        );
        let fps = self.fps();
        ensure!(
            fps > 0.0 && fps <= 30.0 && Duration::try_from_secs_f64(1.0 / fps).is_ok(),
            "Use a positive frame rate up to 30"
        );
        if let Some(seconds) = self.timeout_secs() {
            ensure!(
                Duration::try_from_secs_f64(seconds).is_ok_and(
                    |d| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some()
                ),
                "Use a positive, finite timeout"
            );
        }
        ensure!(!(self.demo && self.bar), "Choose either --demo or --bar");
        ensure!(
            !self.demo || (!self.probe && !self.ui && !self.interactive),
            "--demo cannot be combined with --probe, --ui, or --interactive"
        );
        ensure!(
            !self.bar || (!self.probe && !self.ui && !self.interactive),
            "--bar cannot be combined with --probe, --ui, or --interactive"
        );
        ensure!(
            !self.system_audio() || (self.mode.is_desktop() && self.transport() == Transport::Rust),
            "--system-audio requires --mode linux or --mode windows and the native Rust transport"
        );
        self.monitors().validate()?;
        if let Some(device) = &self.mic_device {
            validate_device_name(device)?;
        }
        if let Some(device) = &self.speaker_device {
            validate_device_name(device)?;
        }
        self.wake_config().validate()?;
        if self.wake_word {
            ensure!(
                !self.probe
                    && !self.login
                    && !self.demo
                    && !self.mcp
                    && !self.install_gnome_extension
                    && !self.check_update
                    && !self.update
                    && !self.reset_task_memory,
                "--wake-word cannot be combined with --probe, --login, --demo, --mcp, --install-gnome-extension, --check-update, --update, or --reset-task-memory"
            );
            ensure!(
                !self.ui && !self.interactive,
                "--wake-word cannot be combined with --ui or --interactive"
            );
            ensure!(
                self.transport() == Transport::Rust,
                "--wake-word requires --transport rust"
            );
        }
        if self.wake_word_enabled() && !self.bar && !self.print_context {
            ensure!(
                !self.ui && !self.interactive && self.transport() == Transport::Rust,
                "Wake-word mode requires --transport rust without --ui or --interactive"
            );
            ensure!(
                self.audio_input.is_none(),
                "Wake-word mode cannot be combined with --audio-input"
            );
        }
        ensure!(
            !self.ui || self.transport() == Transport::Chrome,
            "--ui requires --transport chrome"
        );
        if self.transport() == Transport::Chrome {
            ensure!(!self.interactive, "--interactive requires --transport rust");
            ensure!(
                !self.mic()
                    && !self.wake_word
                    && self.audio_input.is_none()
                    && self.audio_output.is_none()
                    && !self.play_audio(),
                "Headless audio flags require --transport rust"
            );
        }
        if let Some(path) = &self.audio_output {
            ensure!(!path.exists(), "Choose a new file for --audio-output");
        }
        #[cfg(not(windows))]
        if self.speak_labels() {
            ensure!(
                executable("espeak-ng").is_some(),
                "Local readback requires espeak-ng"
            );
        }
        #[cfg(not(windows))]
        if self.mic()
            || self.system_audio()
            || self.play_audio()
            || self.speak_labels()
            || (self.wake_word_enabled() && !self.bar && !self.print_context)
        {
            ensure!(
                executable("pacat").is_some(),
                "Install pacat for microphone, system audio or speaker access"
            );
        }
        Ok(())
    }

    pub fn transport(&self) -> Transport {
        self.transport.unwrap_or(if self.ui {
            Transport::Chrome
        } else {
            Transport::Rust
        })
    }

    pub fn limit(&self) -> Option<Duration> {
        self.timeout_secs()
            .map(Duration::from_secs_f64)
            .or_else(|| {
                (!self.ui && !self.bar && !self.mcp && !self.wake_word_enabled())
                    .then_some(Duration::from_secs(35))
            })
    }

    pub(crate) fn demo(&self) -> bool {
        self.prompt.is_none()
            && self.mode == Mode::Sandbox
            && !self.demo
            && !self.mcp
            && !self.bar
            && !self.ui
            && !self.interactive
            && self.session_mic.or(self.configured_mic()) != Some(true)
            && !self.wake_word_enabled()
            && self.audio_input.is_none()
    }

    pub fn set_prompt(&mut self, prompt: Option<String>) {
        self.prompt = prompt;
    }

    pub fn sandbox_task(&self) -> bool {
        self.demo() && self.steer_on_step2.is_empty()
    }

    pub fn prompt(&self) -> &str {
        if self.demo() {
            "Complete the on-screen task steps in order. Wait after ALL STEPS COMPLETE."
        } else {
            self.prompt.as_deref().unwrap_or_default()
        }
    }
}

#[cfg_attr(not(feature = "wake-word"), allow(dead_code))]
pub(crate) fn default_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
    }
}

pub(crate) fn default_mic_available() -> bool {
    cfg!(windows) || executable("pacat").is_some()
}

#[cfg(unix)]
fn executable_in(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    env::split_paths(path_env?)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(unix)]
pub fn executable(name: &str) -> Option<PathBuf> {
    executable_in(name, env::var_os("PATH").as_deref())
}

#[cfg(windows)]
pub fn executable(name: &str) -> Option<PathBuf> {
    let has_ext = Path::new(name).extension().is_some();
    let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let exts: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    for dir in env::split_paths(&env::var_os("PATH")?) {
        if has_ext {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            continue;
        }
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let plain = dir.join(name);
        if plain.is_file() {
            return Some(plain);
        }
    }
    None
}

#[cfg(any(windows, test))]
const WINDOWS_BROWSER_FAMILIES: &[(&str, &[&str])] = &[
    ("chrome", &["Google", "Chrome", "Application", "chrome.exe"]),
    ("chromium", &["Chromium", "Application", "chromium.exe"]),
    (
        "msedge",
        &["Microsoft", "Edge", "Application", "msedge.exe"],
    ),
];

fn dedup_push(paths: &mut Vec<PathBuf>, seen: &mut Vec<PathBuf>, path: PathBuf) {
    if !path.is_file() {
        return;
    }
    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let duplicate = seen.iter().any(|existing| {
        existing == &key
            || (cfg!(windows)
                && existing
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&key.to_string_lossy()))
    });
    if !duplicate {
        seen.push(key);
        paths.push(path);
    }
}

#[cfg(any(windows, test))]
fn resolve_browser_families<F>(
    families: &[(&str, &[&str])],
    install_roots: &[PathBuf],
    mut find_on_path: F,
) -> Vec<PathBuf>
where
    F: FnMut(&str) -> Option<PathBuf>,
{
    let mut paths = Vec::new();
    let mut seen = Vec::new();
    for &(name, rel_segments) in families {
        // Resolve by family first so Edge on PATH never masks Chrome, while
        // preferring a user's PATH entry over system installs within each family.
        if let Some(found) = find_on_path(name) {
            dedup_push(&mut paths, &mut seen, found);
        }
        for root in install_roots {
            let mut candidate = root.clone();
            for segment in rel_segments {
                candidate.push(segment);
            }
            dedup_push(&mut paths, &mut seen, candidate);
        }
    }
    paths
}

#[cfg(not(windows))]
fn browser_candidates_in(path_env: Option<&OsStr>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = Vec::new();
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ] {
        if let Some(found) = executable_in(name, path_env) {
            dedup_push(&mut paths, &mut seen, found);
        }
    }
    paths
}

pub fn chrome() -> Option<PathBuf> {
    browser_candidates().into_iter().next()
}

pub(crate) fn browser_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let roots: Vec<PathBuf> = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(|var| {
                env::var_os(var)
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .collect();
        resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, executable)
    }
    #[cfg(not(windows))]
    {
        browser_candidates_in(env::var_os("PATH").as_deref())
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn ydotool_socket() -> Option<PathBuf> {
    let path = Path::new("/run/ydotoold/socket");
    env::var_os("YDOTOOL_SOCKET")
        .map(PathBuf::from)
        .or_else(|| path.exists().then(|| path.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_file_supplies_context_and_hyprland_binding_override() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let parse =
            || Options::parse_from(["freefall", "--session-config", path.to_str().unwrap()]);
        assert!(parse().load_session_config().is_err());

        // Hyprland bindings default to on when omitted from config and CLI.
        std::fs::write(&path, r#"{"context":"Speak briefly"}"#)?;
        let mut opts = parse();
        opts.load_session_config()?;
        assert_eq!(opts.context(), Some("Speak briefly"));
        assert!(opts.share_hyprland_bindings());

        // Config can disable Hyprland bindings, and CLI flags override config.
        std::fs::write(
            &path,
            r#"{"context":"Speak briefly","hyprland_bindings":false}"#,
        )?;
        let mut opts = parse();
        opts.load_session_config()?;
        assert!(!opts.share_hyprland_bindings());

        let mut forced_on = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--hyprland-bindings",
        ]);
        forced_on.load_session_config()?;
        assert!(forced_on.share_hyprland_bindings());

        std::fs::write(&path, r#"{"hyprland_bindings":true}"#)?;
        let mut forced_off = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--no-hyprland-bindings",
        ]);
        forced_off.load_session_config()?;
        assert!(!forced_off.share_hyprland_bindings());

        assert_eq!(opts.portal_input(), PortalInputMode::Auto);
        std::fs::write(&path, r#"{"portal_input":"dbus"}"#)?;
        let mut dbus = parse();
        dbus.load_session_config()?;
        assert_eq!(dbus.portal_input(), PortalInputMode::Dbus);
        let mut eis = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--portal-input",
            "eis",
        ]);
        eis.load_session_config()?;
        assert_eq!(eis.portal_input(), PortalInputMode::Eis);

        opts.context = Some("Override".into());
        opts.load_session_config()?;
        assert_eq!(opts.context(), Some("Override"));
        std::fs::write(&path, r#"{"unknown_field":true}"#)?;
        assert!(parse().load_session_config().is_ok());
        std::fs::write(&path, r#"{"context":[123]}"#)?;
        assert!(parse().load_session_config().is_err());
        Ok(())
    }

    #[test]
    fn mic_defaults_on_for_native_desktop_sessions() {
        let desktop = Options::parse_from(["freefall", "--mode", "linux"]);
        assert_eq!(desktop.mic(), default_mic_available());
        assert!(!Options::parse_from(["freefall", "--mode", "linux", "--no-mic"]).mic());
        assert!(Options::try_parse_from(["freefall", "--mic", "--no-mic"]).is_err());
        assert!(!Options::parse_from(["freefall"]).mic());
        assert!(!Options::parse_from(["freefall", "--ui"]).mic());
        let mut opts = Options::parse_from(["freefall", "--mode", "linux"]);
        opts.loaded_config.mic = Some(false);
        assert!(!opts.mic());
    }

    #[test]
    fn planner_is_text_first_even_with_saved_audio_defaults() -> Result<()> {
        let mut cfg: ConfigFile = toml::from_str(
            r#"
            mic = true
            wake_word = true
            system_audio = true
            [planner]
            enabled = true
            meta_prompt = "Verify each milestone"
        "#,
        )?;
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        opts.apply_config(&cfg);
        assert!(opts.planner_enabled());
        assert_eq!(opts.planner_config().instructions, "Verify each milestone");
        assert!(!opts.mic() && !opts.system_audio() && !opts.wake_word_enabled());
        let mut ui = Options::parse_from(["freefall", "--ui"]);
        ui.apply_config(&cfg);
        assert!(!ui.browser_mic());

        let mut explicit = Options::parse_from(["freefall", "--bar", "--mic", "--wake-word"]);
        explicit.apply_config(&cfg);
        assert!(explicit.mic() && explicit.wake_word_enabled());
        assert!(!explicit.system_audio());
        #[cfg(any(target_os = "linux", windows))]
        {
            let system = Options::parse_from([
                "freefall",
                "--mode",
                "linux",
                "--interactive",
                "--planner",
                "--system-audio",
            ]);
            assert!(system.system_audio() && !system.mic());
        }
        cfg.planner.as_mut().unwrap().use_audio_settings = true;
        opts.apply_config(&cfg);
        ui.apply_config(&cfg);
        assert!(opts.mic() && opts.wake_word_enabled() && ui.browser_mic());
        #[cfg(any(target_os = "linux", windows))]
        assert!(opts.system_audio());
        let no_goal = Options::parse_from(["freefall", "--mode", "linux", "--planner"]);
        assert!(
            no_goal
                .validate()
                .unwrap_err()
                .to_string()
                .contains("typed goal")
        );
        Ok(())
    }

    #[test]
    fn planner_timing_edits_preserve_other_settings_and_do_not_save_cli_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from([
            "freefall",
            "--ui",
            "--planner",
            "--planner-interval",
            "10",
            "--planner-review-on-report",
            "false",
            "--planner-meta-prompt",
            "One time",
        ]);
        opts.load_session_config_in(Some(dir.path()))?;
        let active = opts.planner_config();
        assert_eq!(active.interval_seconds, 10);
        assert!(!active.review_on_report);
        let path = opts.save_config_path()?;
        opts.save_review_change(ReviewChange::IntervalSeconds(42))?;
        let mut saved = ConfigFile::load_from_path(&path)?;
        let planner = saved.planner.as_ref().unwrap();
        assert!(!planner.enabled && planner.instructions.is_empty() && planner.review_on_report);
        assert_eq!(planner.interval_seconds, 42);
        saved.context = Some("Changed in another editor".into());
        saved.save_to_path(&path)?;
        opts.save_review_change(ReviewChange::ReviewOnReport(false))?;
        saved.planner.as_mut().unwrap().review_on_report = false;
        assert_eq!(ConfigFile::load_from_path(&path)?, saved);
        assert!(
            opts.save_review_change(ReviewChange::IntervalSeconds(4))
                .is_err()
        );
        assert_eq!(ConfigFile::load_from_path(&path)?, saved);
        Ok(())
    }

    #[test]
    fn defaults_do_not_prompt_on_microphone_or_manual_sessions() {
        let task = Options::parse_from(["freefall"]);
        assert_eq!(task.transport(), Transport::Rust);
        assert!(task.sandbox_task());
        assert_eq!(task.limit(), Some(Duration::from_secs(35)));
        assert!(!task.prompt().is_empty());
        for arg in ["--interactive", "--mic", "--ui"] {
            let opts = Options::parse_from(["freefall", arg]);
            assert!(!opts.sandbox_task());
            assert_eq!(opts.prompt(), "");
        }
        let ui = Options::parse_from(["freefall", "--ui"]);
        assert_eq!(ui.transport(), Transport::Chrome);
        assert_eq!(ui.limit(), None);
    }

    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn system_audio_is_an_opt_in_native_desktop_source() {
        for mode in ["linux", "windows"] {
            let args = ["freefall", "--mode", mode, "--system-audio"];
            let opts = Options::try_parse_from(args).unwrap();
            assert!(!opts.mic);
            assert!(opts.system_audio());
            assert!(opts.cli_config_override_flags().contains(&"--system-audio"));
            assert!(Options::try_parse_from(args.into_iter().chain(["--mic"])).is_ok());
            assert!(
                Options::try_parse_from(args.into_iter().chain(["--audio-input", "sample.wav"]))
                    .is_err()
            );
            assert!(
                Options::parse_from(args.into_iter().chain(["--ui"]))
                    .validate()
                    .is_err()
            );
        }
        assert!(
            Options::parse_from(["freefall", "--system-audio"])
                .validate()
                .is_err()
        );
        assert!(
            Options::parse_from(["freefall", "--mode", "android", "--system-audio"])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn invalid_modes_and_clocks_are_rejected() {
        for args in [
            &["--ui", "--transport", "rust"][..],
            &["--planner-interval", "0"],
            &["--planner-interval", "3601"],
            &["--planner-model", "  "],
            &["--interactive", "--transport", "chrome"],
            &["--ui", "--audio-input", "song.wav"],
            &["--timeout", "NaN"],
            &["--timeout", "0"],
            &["--fps", "0"],
            &["--fps", "31"],
        ] {
            assert!(
                Options::parse_from(std::iter::once("freefall").chain(args.iter().copied()))
                    .validate()
                    .is_err()
            );
        }
        assert!(
            Options::try_parse_from(["freefall", "--mic", "--audio-input", "mic.wav"]).is_err()
        );
    }
    #[test]
    fn probe_doctor_and_login_flags_parse_cleanly() -> Result<()> {
        let probe = Options::try_parse_from(["freefall", "--probe"])?;
        assert!(probe.probe);
        assert!(!probe.login);
        probe.validate()?;

        let doctor = Options::try_parse_from(["freefall", "--doctor"])?;
        assert!(doctor.probe);
        assert!(!doctor.login);
        doctor.validate()?;

        let login = Options::try_parse_from(["freefall", "--login"])?;
        assert!(login.login);
        assert!(!login.probe);
        login.validate()?;

        let install = Options::try_parse_from(["freefall", "--install-gnome-extension"])?;
        assert!(install.install_gnome_extension);
        install.validate()?;
        assert!(
            Options::try_parse_from(["freefall", "--install-gnome-extension", "--demo"]).is_err()
        );

        assert!(Options::try_parse_from(["freefall", "--login", "--probe"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--doctor"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--demo"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--bar"]).is_err());
        Ok(())
    }

    #[test]
    fn idle_timeout_is_opt_in_and_independent_of_the_session_limit() {
        assert!(
            Options::parse_from(["freefall", "--bar"])
                .idle_timeout
                .is_none()
        );
        assert!(Options::try_parse_from(["freefall", "--idle-timeout", "180"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--bar", "--idle-timeout", "0"]).is_err());
        let opts = Options::parse_from([
            "freefall",
            "--bar",
            "--idle-timeout",
            "180",
            "--timeout",
            "600",
        ]);
        assert_eq!(opts.idle_timeout, Some(180));
        assert_eq!(opts.limit(), Some(Duration::from_secs(600)));
    }

    #[test]
    fn demo_and_bar_flags_validate_and_disable_sandbox_auto_prompt() {
        let demo = Options::parse_from(["freefall", "--demo"]);
        assert!(demo.demo);
        assert!(!demo.sandbox_task());
        assert_eq!(demo.prompt(), "");
        assert!(demo.validate().is_ok());

        let linux_demo = Options::parse_from(["freefall", "--mode", "linux", "--demo"]);
        assert!(linux_demo.validate().is_ok());

        let windows_demo = Options::parse_from(["freefall", "--mode", "windows", "--demo"]);
        assert!(windows_demo.validate().is_ok());

        let windows_bar = Options::parse_from(["freefall", "--mode", "windows", "--bar"]);
        assert!(windows_bar.validate().is_ok());

        let mut bar = Options::parse_from(["freefall", "--bar"]);
        assert!(bar.bar);
        assert_eq!(bar.transport(), Transport::Rust);
        assert_eq!(bar.limit(), None);
        assert!(!bar.sandbox_task());
        assert_eq!(bar.prompt(), "");
        assert!(bar.validate().is_ok());
        bar.set_prompt(Some("Highlight settings".into()));
        assert_eq!(bar.prompt(), "Highlight settings");

        for args in [
            &["--demo", "--bar"][..],
            &["--demo", "--ui"],
            &["--demo", "--interactive"],
            &["--demo", "--probe"],
            &["--bar", "--ui"],
            &["--bar", "--interactive"],
            &["--bar", "--probe"],
            &["--bar", "--transport", "chrome", "--mic"],
            &["--bar", "--transport", "chrome", "--wake-word"],
            &["--wake-word", "--demo"],
            &["--wake-word", "--ui"],
            &["--wake-word", "--interactive"],
            &["--wake-word", "--probe"],
            &["--wake-word", "--transport", "chrome"],
            &["--wake-threshold", "0.01"],
            &["--wake-threshold", "1.5"],
            &["--wake-phrase", "   "],
        ] {
            assert!(
                Options::parse_from(std::iter::once("freefall").chain(args.iter().copied()))
                    .validate()
                    .is_err(),
                "expected error for {args:?}"
            );
        }
        #[cfg(any(target_os = "linux", windows))]
        assert!(
            Options::parse_from([
                "freefall",
                "--bar",
                "--transport",
                "chrome",
                "--system-audio",
            ])
            .validate()
            .is_err()
        );
    }

    #[test]
    fn typewriter_flags_override_saved_defaults_in_sessions_and_demos() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        assert!(Options::try_parse_from(["freefall", "--typewriter", "--no-typewriter"]).is_err());
        for (cfg, flag, expected) in [
            (r#"{}"#, None, false),
            (r#"{"typewriter":true,"wake_word":true}"#, None, true),
            (r#"{"typewriter":true}"#, Some("--no-typewriter"), false),
            (r#"{"typewriter":false}"#, Some("--typewriter"), true),
        ] {
            std::fs::write(&path, cfg)?;
            for demo in [false, true] {
                let args = [
                    "freefall",
                    "--mode",
                    "linux",
                    "--config",
                    path.to_str().unwrap(),
                ];
                let mut opts = Options::try_parse_from(
                    args.into_iter().chain(flag).chain(demo.then_some("--demo")),
                )?;
                opts.load_session_config()?;
                assert_eq!(opts.typewriter_enabled(), expected);
                if demo {
                    assert!(!opts.wake_word_enabled());
                    opts.validate()?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn wake_word_defaults_off_and_respects_session_config_and_cli_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");

        // Off by default when omitted from CLI and config.
        let plain = Options::parse_from(["freefall", "--bar"]);
        assert!(!plain.wake_word_enabled());
        assert_eq!(
            plain.wake_config().start_phrases,
            vec![DEFAULT_WAKE_PHRASE.to_owned()]
        );
        assert_eq!(
            plain.wake_config().stop_phrases,
            vec![DEFAULT_STOP_PHRASE.to_owned()]
        );
        assert!(plain.wake_config().chimes);

        // Boolean shorthand in session.json turns it on by default.
        std::fs::write(&path, r#"{"wake_word": true}"#)?;
        let mut from_bool = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        from_bool.load_session_config()?;
        assert!(from_bool.wake_word_enabled());

        // --no-wake-word overrides session.json.
        let mut forced_off = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
            "--no-wake-word",
        ]);
        forced_off.load_session_config()?;
        assert!(!forced_off.wake_word_enabled());

        // Config-level wake_word: true does not break incompatible modes like --ui or --interactive.
        let mut ui_with_cfg = Options::parse_from([
            "freefall",
            "--ui",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        ui_with_cfg.load_session_config()?;
        assert!(!ui_with_cfg.wake_word_enabled());
        ui_with_cfg.validate()?;

        // Full object form in session.json with CLI phrase/chime overrides.
        std::fs::write(
            &path,
            r#"{
              "wake_word": {
                "enabled": true,
                "start_phrases": ["wake computer"],
                "stop_phrases": ["sleep computer"],
                "threshold": 0.35,
                "chimes": false,
                "model_dir": "/tmp/custom-kws"
              }
            }"#,
        )?;
        let mut from_table =
            Options::parse_from(["freefall", "--session-config", path.to_str().unwrap()]);
        from_table.load_session_config()?;
        assert!(from_table.wake_word_enabled());
        assert!(!from_table.sandbox_task());
        assert_eq!(from_table.limit(), None);
        let cfg = from_table.wake_config();
        assert_eq!(cfg.start_phrases, vec!["wake computer"]);
        assert_eq!(cfg.stop_phrases, vec!["sleep computer"]);
        assert!((cfg.threshold - 0.35).abs() < 1e-6);
        assert!(!cfg.chimes);
        assert_eq!(cfg.model_dir, Some(PathBuf::from("/tmp/custom-kws")));

        let mut cli_override = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
            "--wake-phrase",
            "hey landdive",
            "--stop-phrase",
            "stop landdive",
            "--wake-threshold",
            "0.4",
        ]);
        cli_override.load_session_config()?;
        let overridden = cli_override.wake_config();
        assert_eq!(overridden.start_phrases, vec!["hey landdive"]);
        assert_eq!(overridden.stop_phrases, vec!["stop landdive"]);
        assert!((overridden.threshold - 0.4).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn toml_config_supplies_all_defaults_and_cli_overrides_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("landdive");
        std::fs::create_dir_all(&freefall_dir)?;
        let json_path = freefall_dir.join("session.json");
        let toml_path = freefall_dir.join("config.toml");

        // Fallback to session.json when config.toml is absent.
        std::fs::write(&json_path, r#"{"context":"from json","bar_theme":"dark"}"#)?;
        let mut from_json = Options::parse_from(["freefall", "--bar"]);
        from_json.load_session_config_in(Some(dir.path()))?;
        assert_eq!(from_json.context(), Some("from json"));
        assert_eq!(from_json.bar_theme(), BarTheme::Dark);
        assert_eq!(
            from_json.loaded_config_path.as_deref(),
            Some(json_path.as_path())
        );

        // config.toml takes precedence over session.json and populates all configurable fields.
        std::fs::write(
            &toml_path,
            r#"
bar_theme = "dark"
mic = true
mic_device = "alsa_input.usb-Yeti"
system_audio = true
overlay = false
hyprland_bindings = false
portal_input = "dbus"
monitors = "all"
auto_connect = true
play_audio = true
speaker_device = "alsa_output.usb-DAC"
speak_labels = true
reasoning_effort = "high"
fps = 18.0
timeout = 90.0
context = "from toml"

[wake_word]
enabled = true
start_phrases = ["wake up"]
stop_phrases = ["shut down"]
threshold = 0.35
chimes = false

[actions.os]
description = "Show OS"
argv = ["uname", "-sm"]
"#,
        )?;
        let mut from_toml = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        from_toml.load_session_config_in(Some(dir.path()))?;
        assert_eq!(
            from_toml.loaded_config_path.as_deref(),
            Some(toml_path.as_path())
        );
        assert_eq!(from_toml.bar_theme(), BarTheme::Dark);
        assert!(from_toml.mic());
        assert_eq!(
            from_toml.mic_device().as_deref(),
            Some("alsa_input.usb-Yeti")
        );
        #[cfg(any(target_os = "linux", windows))]
        assert!(from_toml.system_audio());
        let mut from_toml_windows = Options::parse_from(["freefall", "--bar", "--mode", "windows"]);
        from_toml_windows.load_session_config_in(Some(dir.path()))?;
        #[cfg(any(target_os = "linux", windows))]
        assert!(from_toml_windows.system_audio());
        let mut from_toml_sandbox = Options::parse_from(["freefall", "--bar"]);
        from_toml_sandbox.load_session_config_in(Some(dir.path()))?;
        assert!(!from_toml_sandbox.system_audio());
        assert!(from_toml.no_overlay());
        assert!(!from_toml.share_hyprland_bindings());
        assert_eq!(from_toml.portal_input(), PortalInputMode::Dbus);
        assert_eq!(from_toml.monitors(), Monitors::All);
        assert!(from_toml.auto_connect());
        assert!(from_toml.play_audio());
        assert_eq!(
            from_toml.speaker_device().as_deref(),
            Some("alsa_output.usb-DAC")
        );
        assert!(from_toml.speak_labels());
        assert_eq!(from_toml.reasoning_effort(), "high");
        assert!((from_toml.fps() - 18.0).abs() < 1e-6);
        assert_eq!(from_toml.timeout_secs(), Some(90.0));
        assert_eq!(from_toml.context(), Some("from toml"));
        assert!(from_toml.wake_word_enabled());
        assert_eq!(from_toml.actions.len(), 1);

        // CLI flags override config.toml (and --config works as an alias for --session-config).
        let mut overridden = Options::parse_from([
            "freefall",
            "--bar",
            "--config",
            toml_path.to_str().unwrap(),
            "--bar-theme",
            "light",
            "--reasoning-effort",
            "xlow",
            "--fps",
            "5",
            "--timeout",
            "20",
            "--context",
            "cli context",
            "--hyprland-bindings",
            "--portal-input",
            "eis",
            "--monitors",
            "focused",
            "--mic-device",
            "default",
            "--speaker-device",
            "alsa_output.hdmi",
            "--no-wake-word",
        ]);
        overridden.load_session_config()?;
        assert_eq!(overridden.bar_theme(), BarTheme::Light);
        assert_eq!(overridden.reasoning_effort(), "xlow");
        assert!((overridden.fps() - 5.0).abs() < 1e-6);
        assert_eq!(overridden.timeout_secs(), Some(20.0));
        assert_eq!(overridden.context(), Some("cli context"));
        assert!(overridden.share_hyprland_bindings());
        assert_eq!(overridden.portal_input(), PortalInputMode::Eis);
        assert_eq!(overridden.monitors(), Monitors::Focused);
        assert_eq!(overridden.mic_device(), None);
        assert_eq!(
            overridden.speaker_device().as_deref(),
            Some("alsa_output.hdmi")
        );
        assert!(!overridden.wake_word_enabled());

        // Config audio flags do not break Chrome --ui transport.
        let mut ui_opts =
            Options::parse_from(["freefall", "--ui", "--config", toml_path.to_str().unwrap()]);
        ui_opts.load_session_config()?;
        assert!(!ui_opts.mic());
        assert!(!ui_opts.play_audio());
        assert!(!ui_opts.system_audio());
        assert!(!ui_opts.wake_word_enabled());
        Ok(())
    }

    #[test]
    fn apply_config_preserves_explicit_cli_overrides_and_updates_non_overridden_fields() {
        let args = [
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--bar-theme",
            "light",
            "--mic",
            "--mic-device",
            "cli-mic",
            "--monitors",
            "all",
            "--no-typewriter",
            "--no-overlay",
            "--no-hyprland-bindings",
            "--portal-input",
            "eis",
            "--auto-connect",
            "--play-audio",
            "--speaker-device",
            "cli-speaker",
            "--speak-labels",
            "--reasoning-effort",
            "high",
            "--fps",
            "5",
            "--timeout",
            "20",
            "--context",
            "ONESHOT DO NOT SAVE",
            "--no-planner",
            "--no-wake-word",
            "--wake-phrase",
            "cli start",
            "--stop-phrase",
            "cli stop",
            "--wake-threshold",
            "0.42",
            "--wake-model-dir",
            "/tmp/cli-kws",
            "--no-wake-chimes",
            #[cfg(any(target_os = "linux", windows))]
            "--system-audio",
        ];

        let mut opts = Options::parse_from(args);
        let mut updated = ConfigFile {
            bar_theme: Some(BarTheme::Dark),
            close_to_tray: Some(true),
            auto_update: Some(false),
            mic: Some(false),
            mic_device: Some("config-mic".into()),
            system_audio: Some(false),
            overlay: Some(true),
            monitors: Some(Monitors::Focused),
            typewriter: Some(true),
            hyprland_bindings: Some(true),
            portal_input: Some(PortalInputMode::Dbus),
            auto_connect: Some(false),
            play_audio: Some(false),
            speaker_device: Some("config-speaker".into()),
            speak_labels: Some(false),
            reasoning_effort: Some("low".into()),
            fps: Some(24.0),
            timeout: Some(180.0),
            context: Some("permanent context".into()),
            planner: Some(PlannerConfig {
                enabled: true,
                use_audio_settings: true,
                ..Default::default()
            }),
            llm: None,
            stt: None,
            wake_word: None,
            actions: Actions::default(),
            ..Default::default()
        };
        updated.set_wake_config(&WakeConfig {
            enabled: true,
            start_phrases: vec!["config start".into()],
            stop_phrases: vec!["config stop".into()],
            threshold: 0.25,
            chimes: true,
            model_dir: Some(PathBuf::from("/tmp/config-kws")),
        });
        updated.actions.insert(
            "os".into(),
            crate::actions::Action {
                description: "Show OS".into(),
                argv: vec!["uname".into()],
            },
        );

        opts.apply_config(&updated);

        // Every explicit CLI override must remain in force.
        assert_eq!(opts.bar_theme(), BarTheme::Light);
        assert!(opts.mic());
        assert_eq!(opts.mic_device().as_deref(), Some("cli-mic"));
        #[cfg(any(target_os = "linux", windows))]
        assert!(opts.system_audio());
        assert!(!opts.overlay());
        assert_eq!(opts.monitors(), Monitors::All);
        assert!(!opts.typewriter_enabled());
        assert!(!opts.share_hyprland_bindings());
        assert_eq!(opts.portal_input(), PortalInputMode::Eis);
        assert!(opts.auto_connect());
        assert!(opts.play_audio());
        assert_eq!(opts.speaker_device().as_deref(), Some("cli-speaker"));
        assert!(opts.speak_labels());
        assert_eq!(opts.reasoning_effort(), "high");
        assert!((opts.fps() - 5.0).abs() < 1e-6);
        assert_eq!(opts.timeout_secs(), Some(20.0));
        assert_eq!(opts.context(), Some("ONESHOT DO NOT SAVE"));
        assert!(!opts.planner_enabled());
        assert!(!opts.wake_word_enabled());
        let wake = opts.wake_config();
        assert!(!wake.enabled);
        assert_eq!(wake.start_phrases, vec!["cli start"]);
        assert_eq!(wake.stop_phrases, vec!["cli stop"]);
        assert!((wake.threshold - 0.42).abs() < 1e-6);
        assert!(!wake.chimes);
        assert_eq!(wake.model_dir, Some(PathBuf::from("/tmp/cli-kws")));
        // Non-CLI config state (actions + loaded_config) still updates live.
        assert_eq!(opts.actions.len(), 1);
        assert_eq!(opts.loaded_config, updated);

        // Without CLI overrides, apply_config updates every configurable field live.
        let mut plain = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        plain.apply_config(&updated);
        assert_eq!(plain.monitors(), Monitors::Focused);
        assert!(plain.typewriter_enabled());
        assert_eq!(plain.bar_theme(), BarTheme::Dark);
        assert!(plain.close_to_tray());
        assert!(!plain.mic());
        assert_eq!(plain.mic_device().as_deref(), Some("config-mic"));
        assert_eq!(plain.speaker_device().as_deref(), Some("config-speaker"));
        assert!(plain.overlay());
        assert!(plain.share_hyprland_bindings());
        assert_eq!(plain.portal_input(), PortalInputMode::Dbus);
        assert_eq!(plain.reasoning_effort(), "low");
        assert!((plain.fps() - 24.0).abs() < 1e-6);
        assert_eq!(plain.timeout_secs(), Some(180.0));
        assert_eq!(plain.context(), Some("permanent context"));
        assert!(plain.planner_enabled());
        assert!(plain.wake_word_enabled());
        assert_eq!(plain.wake_config().start_phrases, vec!["config start"]);
    }

    #[test]
    fn monitors_parsing_round_trips_keywords_and_specific_selectors() -> Result<()> {
        assert_eq!("focused".parse::<Monitors>()?, Monitors::Focused);
        assert_eq!("PRIMARY".parse::<Monitors>()?, Monitors::Primary);
        assert_eq!("All".parse::<Monitors>()?, Monitors::All);
        assert_eq!("2".parse::<Monitors>()?, Monitors::Select("2".into()));
        assert_eq!(
            r" \\.\DISPLAY2 ".parse::<Monitors>()?,
            Monitors::Select(r"\\.\DISPLAY2".into())
        );
        assert_eq!(
            "Dell U2720Q".parse::<Monitors>()?,
            Monitors::Select("Dell U2720Q".into())
        );
        assert!("".parse::<Monitors>().is_err());
        assert!("   ".parse::<Monitors>().is_err());
        assert!("bad\nline".parse::<Monitors>().is_err());

        let mut opts =
            Options::parse_from(["freefall", "--mode", "windows", "--monitors", "DISPLAY2"]);
        assert_eq!(opts.monitors(), Monitors::Select("DISPLAY2".into()));
        opts.set_monitors(Monitors::All);
        assert_eq!(opts.monitors(), Monitors::All);

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let cfg = ConfigFile {
            monitors: Some(Monitors::Select("DISPLAY2".into())),
            ..Default::default()
        };
        cfg.save_to_path(&path)?;
        let loaded = ConfigFile::load_from_path(&path)?;
        assert_eq!(loaded.monitors, Some(Monitors::Select("DISPLAY2".into())));
        Ok(())
    }

    #[test]
    fn transient_session_context_stays_separate_from_persistent_config() {
        let mut opts = Options::parse_from(["freefall", "--bar", "--context", "CLI context"]);
        assert_eq!(opts.session_context(), None);

        opts.set_session_context(Some("   \n  ".into()));
        assert_eq!(opts.session_context(), None);

        opts.set_session_context(Some("  Temporary task notes  ".into()));
        assert_eq!(opts.session_context(), Some("Temporary task notes"));
        assert_eq!(opts.context(), Some("CLI context"));

        let cfg = ConfigFile {
            context: Some("Saved default context".into()),
            ..Default::default()
        };
        opts.apply_config(&cfg);
        assert_eq!(opts.session_context(), Some("Temporary task notes"));
        assert_eq!(
            opts.loaded_config.context.as_deref(),
            Some("Saved default context")
        );

        opts.set_session_context(None);
        assert_eq!(opts.session_context(), None);
    }

    #[test]
    fn allow_multiple_and_close_to_tray_defaults() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        assert!(!opts.allow_multiple);
        assert!(!opts.close_to_tray());

        let multi = Options::parse_from(["freefall", "--bar", "--allow-multiple"]);
        assert!(multi.allow_multiple);
        assert!(multi.bar);

        let check = Options::parse_from(["freefall", "--check-update"]);
        assert!(check.check_update);
        assert!(!check.update);
        assert!(check.validate().is_ok());

        let update = Options::parse_from(["freefall", "--update"]);
        assert!(update.update);
        assert!(!update.check_update);
        assert!(update.validate().is_ok());

        let mut no_auto = Options::parse_from(["freefall", "--bar", "--no-auto-update"]);
        assert!(!no_auto.auto_update());
        no_auto.apply_config(&ConfigFile {
            auto_update: Some(true),
            ..Default::default()
        });
        assert!(!no_auto.auto_update());

        let mut cfg_auto = Options::parse_from(["freefall", "--bar"]);
        cfg_auto.apply_config(&ConfigFile {
            auto_update: Some(false),
            ..Default::default()
        });
        assert!(!cfg_auto.auto_update());

        let mut with_cfg = Options::parse_from(["freefall", "--bar"]);
        with_cfg.apply_config(&ConfigFile {
            close_to_tray: Some(true),
            ..ConfigFile::default()
        });
        assert!(with_cfg.close_to_tray());
    }

    #[test]
    fn llm_and_stt_cli_flags_merge_with_config_presets_and_panel_injection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[llm]
provider = "openai-compatible"
preset = "qwen"
base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1"
model = "qwen-vl-max"
api_key = "sk-from-toml"
api_key_env = "DASHSCOPE_API_KEY"
agent_mode = "guide"
uia_enabled = true
max_steps = 15
confirm_dangerous = true

[stt]
enabled = true
base_url = "https://api.openai.com/v1"
model = "whisper-1"
language = "zh"
"#,
        )?;

        let mut from_cfg =
            Options::parse_from(["freefall", "--config", path.to_str().unwrap(), "--bar"]);
        from_cfg.load_session_config()?;
        from_cfg.validate()?;
        assert!(from_cfg.uses_custom_llm());
        let llm = from_cfg.llm_config();
        assert_eq!(llm.provider, LlmProviderKind::OpenAiCompatible);
        assert_eq!(llm.preset, "qwen");
        assert_eq!(llm.model, "qwen-vl-max");
        assert_eq!(llm.api_key, "sk-from-toml");
        assert_eq!(llm.agent_mode, AgentMode::Guide);
        assert_eq!(llm.max_steps, 15);
        assert!(llm.uia_enabled);
        assert!(llm.confirm_dangerous);

        // CLI preset + explicit overrides win over config.toml.
        let mut cli = Options::parse_from([
            "freefall",
            "--config",
            path.to_str().unwrap(),
            "--llm-preset",
            "anthropic",
            "--llm-model",
            "claude-3-7-sonnet",
            "--agent-mode",
            "dry-run",
            "--no-uia",
            "--max-steps",
            "42",
            "--no-confirm-dangerous",
            "--stt-model",
            "gpt-4o-mini-transcribe",
            "--stt-language",
            "en",
        ]);
        cli.load_session_config()?;
        cli.validate()?;
        let overridden = cli.llm_config();
        assert_eq!(overridden.provider, LlmProviderKind::Anthropic);
        assert_eq!(overridden.preset, "anthropic");
        assert_eq!(overridden.base_url, "https://api.anthropic.com");
        assert_eq!(overridden.model, "claude-3-7-sonnet");
        assert_eq!(overridden.agent_mode, AgentMode::DryRun);
        assert!(!overridden.uia_enabled);
        assert_eq!(overridden.max_steps, 42);
        assert!(!overridden.confirm_dangerous);
        let stt = cli.stt_config();
        assert!(stt.enabled);
        assert_eq!(stt.model, "gpt-4o-mini-transcribe");
        assert_eq!(stt.language, "en");
        assert!(cli.cli_config_override_flags().contains(&"--llm-preset"));
        assert!(cli.cli_config_override_flags().contains(&"--agent-mode"));
        assert!(cli.cli_config_override_flags().contains(&"--no-uia"));

        // Provider vendor aliases apply matching preset defaults.
        let ollama = Options::parse_from(["freefall", "--provider", "ollama"]);
        ollama.validate()?;
        assert!(ollama.uses_custom_llm());
        assert_eq!(ollama.llm_config().base_url, "http://127.0.0.1:11434/v1");
        assert!(!ollama.llm_config().requires_api_key());

        let skydive = Options::parse_from(["freefall", "--provider", "skydive"]);
        skydive.validate()?;
        assert!(!skydive.uses_custom_llm());

        // Panel injection via with_llm_config takes effect immediately.
        let mut injected = Options::parse_from(["freefall", "--bar"]);
        let mut custom = LlmConfig::default();
        custom.apply_preset("gemini");
        custom.api_key = "AIza-test-injected".into();
        injected.with_llm_config(custom.clone(), SttConfig::default());
        assert_eq!(injected.llm_config(), custom);

        // Invalid provider / preset / max-steps are rejected.
        assert!(
            Options::parse_from(["freefall", "--provider", "unknown-vendor"])
                .validate()
                .is_err()
        );
        assert!(
            Options::parse_from(["freefall", "--llm-preset", "nonexistent"])
                .validate()
                .is_err()
        );
        // 0 means unlimited steps (model decides); out-of-range max-steps (>2000) is rejected.
        let unlimited = Options::parse_from([
            "landdive",
            "--provider",
            "gemini-live",
            "--max-steps",
            "0",
            "--game-mode",
            "--coordinate-grid",
            "--stream-fps",
            "1.5",
            "--frame-diff",
            "0.02",
        ]);
        unlimited.validate()?;
        let u_cfg = unlimited.llm_config();
        assert!(u_cfg.is_live_stream());
        assert_eq!(u_cfg.max_steps, 0);
        assert!(u_cfg.realtime_game_mode);
        assert!(u_cfg.coordinate_grid);
        assert!((u_cfg.stream_fps - 1.5).abs() < 1e-6);
        assert!((u_cfg.frame_diff_threshold - 0.02).abs() < 1e-6);

        assert!(
            Options::parse_from(["freefall", "--max-steps", "2001"])
                .validate()
                .is_err()
        );
        assert!(
            Options::parse_from(["freefall", "--stt-preset", "nonexistent-stt"])
                .validate()
                .is_err()
        );

        // v0.9.0 flags: --no-instant, --grounder-*, --stt-backend, --stt-preset.
        let v090 = Options::parse_from([
            "landdive",
            "--no-instant",
            "--grounder-base-url",
            "http://127.0.0.1:11434/v1",
            "--grounder-model",
            "qwen2.5vl:3b",
            "--grounder-api-key",
            "sk-grounder-cli",
            "--stt-preset",
            "groq",
            "--stt-backend",
            "openai-compatible",
        ]);
        v090.validate()?;
        let v090_llm = v090.llm_config();
        assert!(!v090_llm.instant_commands);
        let g = v090_llm.grounder.expect("grounder enabled by CLI flags");
        assert!(g.enabled);
        assert_eq!(g.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(g.model, "qwen2.5vl:3b");
        assert_eq!(g.api_key, "sk-grounder-cli");
        let v090_stt = v090.stt_config();
        assert!(v090_stt.enabled);
        assert_eq!(v090_stt.preset, "groq");
        assert_eq!(v090_stt.backend, SttBackendKind::OpenAiCompatible);
        assert!(v090.cli_config_override_flags().contains(&"--no-instant"));
        assert!(v090.cli_config_override_flags().contains(&"--grounder-base-url"));
        assert!(v090.cli_config_override_flags().contains(&"--grounder-model"));
        assert!(v090.cli_config_override_flags().contains(&"--grounder-api-key"));
        assert!(v090.cli_config_override_flags().contains(&"--stt-preset"));
        assert!(v090.cli_config_override_flags().contains(&"--stt-backend"));

        let native_stt = Options::parse_from(["landdive", "--stt-backend", "windows-native"]);
        native_stt.validate()?;
        assert_eq!(native_stt.stt_config().backend, SttBackendKind::WindowsNative);
        assert!(native_stt.stt_config().is_ready());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_browser_candidates_deduplicate_symlinks_and_include_chromium_browser() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let opt = dir.path().join("opt");
        let bin1 = dir.path().join("bin1");
        let bin2 = dir.path().join("bin2");
        fs::create_dir_all(&opt)?;
        fs::create_dir_all(&bin1)?;
        fs::create_dir_all(&bin2)?;

        let write_exec = |path: &Path| -> Result<()> {
            fs::write(path, "#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            Ok(())
        };

        let real_chrome = opt.join("google-chrome");
        write_exec(&real_chrome)?;
        let link_chrome = bin1.join("google-chrome");
        let link_stable = bin1.join("google-chrome-stable");
        symlink(&real_chrome, &link_chrome)?;
        symlink(&real_chrome, &link_stable)?;

        let chromium_browser = bin2.join("chromium-browser");
        write_exec(&chromium_browser)?;

        let path_env = env::join_paths([&bin1, &bin2])?;
        let candidates = browser_candidates_in(Some(path_env.as_os_str()));
        assert_eq!(candidates, vec![link_chrome, chromium_browser]);
        Ok(())
    }

    #[test]
    fn browser_families_prefer_path_within_family_without_edge_masking_chrome() -> Result<()> {
        // Keep extensionless lookup names so Windows PATHEXT (.cmd/.bat) continues to work.
        assert_eq!(
            WINDOWS_BROWSER_FAMILIES
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>(),
            vec!["chrome", "chromium", "msedge"]
        );

        let dir = tempfile::tempdir()?;
        let program_files = dir.path().join("ProgramFiles");
        let local_appdata = dir.path().join("LocalAppData");
        let path_dir = dir.path().join("PathBin");

        let sys_chrome = program_files
            .join("Google")
            .join("Chrome")
            .join("Application")
            .join("chrome.exe");
        let user_chrome = local_appdata
            .join("Google")
            .join("Chrome")
            .join("Application")
            .join("chrome.exe");
        let sys_edge = program_files
            .join("Microsoft")
            .join("Edge")
            .join("Application")
            .join("msedge.exe");
        let path_edge = path_dir.join("msedge.cmd");
        let path_chrome = path_dir.join("chrome.cmd");

        for file in [
            &sys_chrome,
            &user_chrome,
            &sys_edge,
            &path_edge,
            &path_chrome,
        ] {
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(file, b"stub")?;
        }

        let roots = vec![program_files.clone(), local_appdata.clone()];

        // Edge on PATH must never mask installed Chrome.
        let edge_only_on_path =
            resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, |name| {
                (name == "msedge").then(|| path_edge.clone())
            });
        assert_eq!(
            edge_only_on_path,
            vec![
                sys_chrome.clone(),
                user_chrome.clone(),
                path_edge.clone(),
                sys_edge.clone(),
            ]
        );

        // Within each family, a user's PATH entry comes before system installs.
        let chrome_and_edge_on_path =
            resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, |name| match name {
                "chrome" => Some(path_chrome.clone()),
                "msedge" => Some(path_edge.clone()),
                _ => None,
            });
        assert_eq!(
            chrome_and_edge_on_path,
            vec![
                path_chrome,
                sys_chrome.clone(),
                user_chrome.clone(),
                path_edge,
                sys_edge.clone(),
            ]
        );

        // A PATH entry pointing at the same binary as an install root is deduplicated.
        let deduped = resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, |name| {
            (name == "chrome").then(|| sys_chrome.clone())
        });
        assert_eq!(deduped, vec![sys_chrome, user_chrome, sys_edge]);
        Ok(())
    }

    #[test]
    fn mcp_flag_parses_validates_and_disables_demo_wake_and_timeout() -> Result<()> {
        let mcp = Options::try_parse_from(["landdive", "--mcp"])?;
        assert!(mcp.mcp);
        assert!(!mcp.demo());
        assert!(!mcp.wake_word_enabled());
        assert_eq!(mcp.limit(), None);
        mcp.validate()?;

        for conflict in ["--bar", "--probe", "--demo", "--login", "--ui", "--interactive"] {
            assert!(
                Options::try_parse_from(["landdive", "--mcp", conflict]).is_err(),
                "--mcp should conflict with {conflict}"
            );
        }
        assert!(
            Options::parse_from(["landdive", "--mcp", "--wake-word"])
                .validate()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn task_memory_planner_and_llm_speed_flags_round_trip_with_config_toml() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg_path = dir.path().join("config.toml");

        let llm = LlmConfig {
            reasoning_effort: "high".into(),
            service_tier: "fast".into(),
            ..LlmConfig::default()
        };
        let saved = ConfigFile {
            task_memory: Some(true),
            reasoning_effort: Some("xhigh".into()),
            planner: Some(PlannerConfig {
                enabled: true,
                reasoning_effort: "xhigh".into(),
                service_tier: "fast".into(),
                ..Default::default()
            }),
            llm: Some(llm),
            ..Default::default()
        };
        saved.save_to_path(&cfg_path)?;

        // Loading persisted config.toml restores task_memory, planner speed, and LLM tuning.
        let mut from_cfg = Options::parse_from([
            "landdive",
            "--prompt",
            "check status",
            "--config",
            cfg_path.to_str().unwrap(),
        ]);
        from_cfg.load_session_config()?;
        from_cfg.validate()?;
        assert!(from_cfg.task_memory_enabled());
        assert_eq!(from_cfg.reasoning_effort(), "xhigh");
        let planner = from_cfg.planner_config();
        assert_eq!(planner.reasoning_effort, "xhigh");
        assert_eq!(planner.service_tier, "fast");
        assert!(planner.fast_mode());
        assert_eq!(planner.request_service_tier(), Some("priority"));
        let llm_cfg = from_cfg.llm_config();
        assert_eq!(llm_cfg.reasoning_effort, "high");
        assert_eq!(llm_cfg.service_tier, "fast");
        assert_eq!(llm_cfg.request_service_tier(), Some("priority"));

        // Explicit CLI overrides take precedence over config.toml and register in override flags.
        let mut overridden = Options::parse_from([
            "landdive",
            "--prompt",
            "check status",
            "--config",
            cfg_path.to_str().unwrap(),
            "--no-task-memory",
            "--reasoning-effort",
            "xhigh",
            "--planner-reasoning-effort",
            "medium",
            "--planner-service-tier",
            "default",
            "--llm-reasoning-effort",
            "xhigh",
            "--llm-service-tier",
            "flex",
        ]);
        overridden.load_session_config()?;
        overridden.validate()?;
        assert!(!overridden.task_memory_enabled());
        let planner_ov = overridden.planner_config();
        assert_eq!(planner_ov.reasoning_effort, "medium");
        assert!(planner_ov.service_tier.is_empty());
        assert!(!planner_ov.fast_mode());
        let llm_ov = overridden.llm_config();
        assert_eq!(llm_ov.reasoning_effort, "xhigh");
        assert_eq!(llm_ov.service_tier, "flex");
        assert_eq!(llm_ov.request_service_tier(), Some("flex"));
        let flags = overridden.cli_config_override_flags();
        assert!(flags.contains(&"--no-task-memory"));
        assert!(flags.contains(&"--planner-reasoning-effort"));
        assert!(flags.contains(&"--planner-service-tier"));
        assert!(flags.contains(&"--llm-reasoning-effort"));
        assert!(flags.contains(&"--llm-service-tier"));

        // Default without config/CLI keeps task_memory disabled; --task-memory enables it.
        let plain = Options::parse_from(["landdive"]);
        assert!(!plain.task_memory_enabled());
        let enabled_cli = Options::parse_from(["landdive", "--task-memory"]);
        assert!(enabled_cli.task_memory_enabled());
        assert!(
            enabled_cli
                .cli_config_override_flags()
                .contains(&"--task-memory")
        );

        // Mutually exclusive & reset flags behave as expected.
        assert!(
            Options::try_parse_from(["landdive", "--task-memory", "--no-task-memory"]).is_err()
        );
        let reset = Options::try_parse_from(["landdive", "--reset-task-memory"])?;
        assert!(reset.reset_task_memory);
        assert!(!reset.task_memory_enabled());
        reset.validate()?;
        for conflict in ["--bar", "--probe", "--demo", "--login", "--mcp"] {
            assert!(
                Options::try_parse_from(["landdive", "--reset-task-memory", conflict]).is_err(),
                "--reset-task-memory should conflict with {conflict}"
            );
        }

        // Invalid LLM / planner speed overrides fail validate().
        assert!(
            Options::parse_from(["landdive", "--llm-reasoning-effort", "bogus"])
                .validate()
                .is_err()
        );
        assert!(
            Options::parse_from(["landdive", "--llm-service-tier", "turbo"])
                .validate()
                .is_err()
        );
        assert!(
            Options::parse_from(["landdive", "--planner-service-tier", "Fast Mode"])
                .validate()
                .is_err()
        );

        // `save_review_change` preserves persisted task_memory and planner/llm speed fields.
        from_cfg.save_review_change(ReviewChange::IntervalSeconds(30))?;
        let reloaded = ConfigFile::load_from_path(&cfg_path)?;
        assert_eq!(reloaded.task_memory, Some(true));
        let reloaded_planner = reloaded.planner.unwrap();
        assert_eq!(reloaded_planner.interval_seconds, 30);
        assert_eq!(reloaded_planner.reasoning_effort, "xhigh");
        assert_eq!(reloaded_planner.service_tier, "fast");
        let reloaded_llm = reloaded.llm.unwrap();
        assert_eq!(reloaded_llm.reasoning_effort, "high");
        assert_eq!(reloaded_llm.service_tier, "fast");
        Ok(())
    }

    #[test]
    fn ios_view_flag_overrides_config_and_only_affects_ios_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "ios_wda_url = \"http://127.0.0.1:8100\"\nios_mjpeg_url = \"off\"\nios_view = \"text\"\n",
        )?;

        let mut from_cfg = Options::parse_from([
            "landdive",
            "--mode",
            "ios",
            "--config",
            path.to_str().unwrap(),
        ]);
        from_cfg.load_session_config()?;
        assert_eq!(from_cfg.ios_view(), IosView::Text);
        assert!(from_cfg.ios_text_only());
        assert_eq!(from_cfg.ios_mjpeg_url().as_deref(), Some("off"));
        assert!(!from_cfg.cli_config_override_flags().contains(&"--ios-view"));

        let mut overridden = Options::parse_from([
            "landdive",
            "--mode",
            "ios",
            "--config",
            path.to_str().unwrap(),
            "--ios-wda-url",
            "http://127.0.0.1:8200",
            "--ios-mjpeg-url",
            "http://127.0.0.1:9200",
            "--ios-view",
            "window",
        ]);
        overridden.load_session_config()?;
        assert_eq!(overridden.ios_view(), IosView::Window);
        assert!(!overridden.ios_text_only());
        assert_eq!(
            overridden.ios_wda_url().as_deref(),
            Some("http://127.0.0.1:8200")
        );
        assert_eq!(
            overridden.ios_mjpeg_url().as_deref(),
            Some("http://127.0.0.1:9200")
        );
        let flags = overridden.cli_config_override_flags();
        assert!(flags.contains(&"--ios-wda-url"));
        assert!(flags.contains(&"--ios-mjpeg-url"));
        assert!(flags.contains(&"--ios-view"));

        for mode in ["sandbox", "linux", "windows", "android"] {
            let mut other = Options::parse_from([
                "landdive",
                "--mode",
                mode,
                "--config",
                path.to_str().unwrap(),
                "--ios-view",
                "text",
            ]);
            other.load_session_config()?;
            assert!(!other.ios_text_only(), "mode {mode} must ignore ios_view");
        }
        Ok(())
    }
}
