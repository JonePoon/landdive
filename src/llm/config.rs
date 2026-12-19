//! Multi-LLM provider configuration, presets, API key resolution, and secret redaction.
use std::env;

use anyhow::{Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Protocol family used to talk to the visual LLM backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum LlmProviderKind {
    #[default]
    #[serde(rename = "openai-compatible", alias = "open-ai-compatible")]
    #[value(name = "openai-compatible", alias = "open-ai-compatible")]
    OpenAiCompatible,
    Anthropic,
    Gemini,
    #[serde(rename = "gemini-live", alias = "gemini_live", alias = "live")]
    #[value(name = "gemini-live", alias = "live")]
    GeminiLive,
    Skydive,
}

impl LlmProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "OpenAI 兼容",
            Self::Anthropic => "Anthropic Claude",
            Self::Gemini => "Google Gemini",
            Self::GeminiLive => "Gemini Live 屏幕流",
            Self::Skydive => "OpenAI Skydive",
        }
    }

    /// Parse provider kind from canonical names or common vendor aliases.
    pub fn parse_loose(raw: &str) -> Option<Self> {
        let key = raw.trim().to_ascii_lowercase();
        match key.as_str() {
            "openai-compatible"
            | "openai_compatible"
            | "openai"
            | "oai"
            | "compatible"
            | "deepseek"
            | "qwen"
            | "dashscope"
            | "glm"
            | "zhipu"
            | "siliconflow"
            | "openrouter"
            | "ollama"
            | "lmstudio"
            | "lm-studio"
            | "vllm"
            | "local"
            | "custom" => Some(Self::OpenAiCompatible),
            "anthropic" | "claude" => Some(Self::Anthropic),
            "gemini" | "google" | "google-gemini" | "google_gemini" => Some(Self::Gemini),
            "gemini-live" | "gemini_live" | "live" | "gemini-stream" | "screen-stream" => {
                Some(Self::GeminiLive)
            }
            "skydive" | "webrtc" | "chatgpt" => Some(Self::Skydive),
            _ => None,
        }
    }
}

/// Speech-to-text execution backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SttBackendKind {
    /// Windows built-in offline speech recognition (`System.Speech`, zero API key).
    #[default]
    #[serde(rename = "windows-native", alias = "windows_native", alias = "windows")]
    #[value(name = "windows-native", alias = "windows")]
    WindowsNative,
    /// OpenAI-compatible `/audio/transcriptions` endpoint (local whisper.cpp or cloud).
    #[serde(
        rename = "openai-compatible",
        alias = "open-ai-compatible",
        alias = "openai_compatible"
    )]
    #[value(name = "openai-compatible", alias = "open-ai-compatible")]
    OpenAiCompatible,
}

impl SttBackendKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::WindowsNative => "Windows 原生离线 (免费)",
            Self::OpenAiCompatible => "Whisper 兼容接口",
        }
    }

    /// Parse STT backend kind from canonical names or common aliases.
    pub fn parse_loose(raw: &str) -> Option<Self> {
        let key = raw.trim().to_ascii_lowercase();
        match key.as_str() {
            "windows-native"
            | "windows_native"
            | "windows"
            | "native"
            | "win"
            | "sapi"
            | "system-speech"
            | "offline" => Some(Self::WindowsNative),
            "openai-compatible"
            | "open-ai-compatible"
            | "openai_compatible"
            | "openai"
            | "whisper"
            | "whisper-local"
            | "whisper.cpp"
            | "siliconflow"
            | "groq"
            | "http"
            | "api" => Some(Self::OpenAiCompatible),
            _ => None,
        }
    }
}

/// Built-in preset template for speech-to-text voice input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SttPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub backend: SttBackendKind,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub api_key_env: &'static str,
    pub requires_key: bool,
}

pub const STT_PRESETS: &[SttPreset] = &[
    SttPreset {
        id: "windows-native",
        label: "Windows 原生离线 (免费)",
        backend: SttBackendKind::WindowsNative,
        base_url: "",
        default_model: "system-speech",
        api_key_env: "",
        requires_key: false,
    },
    SttPreset {
        id: "whisper-local",
        label: "本地 whisper.cpp (免费)",
        backend: SttBackendKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8178/v1",
        default_model: "whisper-1",
        api_key_env: "",
        requires_key: false,
    },
    SttPreset {
        id: "siliconflow",
        label: "硅基流动 SenseVoice (免费额度)",
        backend: SttBackendKind::OpenAiCompatible,
        base_url: "https://api.siliconflow.cn/v1",
        default_model: "FunAudioLLM/SenseVoiceSmall",
        api_key_env: "SILICONFLOW_API_KEY",
        requires_key: true,
    },
    SttPreset {
        id: "groq",
        label: "Groq Whisper (免费额度)",
        backend: SttBackendKind::OpenAiCompatible,
        base_url: "https://api.groq.com/openai/v1",
        default_model: "whisper-large-v3-turbo",
        api_key_env: "GROQ_API_KEY",
        requires_key: true,
    },
    SttPreset {
        id: "openai",
        label: "OpenAI Whisper",
        backend: SttBackendKind::OpenAiCompatible,
        base_url: "https://api.openai.com/v1",
        default_model: "whisper-1",
        api_key_env: "OPENAI_API_KEY",
        requires_key: true,
    },
];

/// Lookup an STT preset by canonical id (case-insensitive) or common alias.
pub fn find_stt_preset(id: &str) -> Option<&'static SttPreset> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(preset) = STT_PRESETS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(trimmed))
    {
        return Some(preset);
    }
    let alias = match trimmed.to_ascii_lowercase().as_str() {
        "windows" | "native" | "win" | "windows_native" | "system-speech" | "offline" => {
            "windows-native"
        }
        "local" | "whisper" | "whisper.cpp" | "whisper_local" | "whispercpp" => "whisper-local",
        "sensevoice" | "sf" => "siliconflow",
        "groq-whisper" => "groq",
        "openai-whisper" | "whisper-1" => "openai",
        _ => return None,
    };
    STT_PRESETS.iter().find(|p| p.id == alias)
}

/// Execution policy for desktop actions returned by the LLM agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum AgentMode {
    /// Execute pointer, keyboard, app-launch, and ink annotation commands.
    #[default]
    Drive,
    /// Block all input actions; allow screen ink annotations only.
    Guide,
    /// Convert input actions into orange screen preview annotations without acting.
    DryRun,
}

impl AgentMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Drive => "自动操控 (Drive)",
            Self::Guide => "仅标注指导 (Guide)",
            Self::DryRun => "演练预览 (Dry-run)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Drive => "Drive",
            Self::Guide => "Guide",
            Self::DryRun => "Dry-run",
        }
    }
}

/// Built-in preset template for an LLM provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: LlmProviderKind,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub api_key_env: &'static str,
    pub requires_key: bool,
}

pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o",
        api_key_env: "OPENAI_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-chat",
        api_key_env: "DEEPSEEK_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "qwen",
        label: "通义千问 (DashScope)",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        default_model: "qwen-vl-max",
        api_key_env: "DASHSCOPE_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "glm",
        label: "智谱 GLM",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        default_model: "glm-4v-plus",
        api_key_env: "ZHIPU_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "siliconflow",
        label: "硅基流动 (SiliconFlow)",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "https://api.siliconflow.cn/v1",
        default_model: "Qwen/Qwen2.5-VL-72B-Instruct",
        api_key_env: "SILICONFLOW_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "openrouter",
        label: "OpenRouter",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "https://openrouter.ai/api/v1",
        default_model: "anthropic/claude-sonnet-4",
        api_key_env: "OPENROUTER_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "anthropic",
        label: "Anthropic Claude",
        kind: LlmProviderKind::Anthropic,
        base_url: "https://api.anthropic.com",
        default_model: "claude-sonnet-4-20250514",
        api_key_env: "ANTHROPIC_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "gemini",
        label: "Google Gemini",
        kind: LlmProviderKind::Gemini,
        base_url: "https://generativelanguage.googleapis.com",
        default_model: "gemini-2.5-flash",
        api_key_env: "GEMINI_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "gemini-live",
        label: "Gemini Live 实时流 (免费层)",
        kind: LlmProviderKind::GeminiLive,
        base_url: "https://generativelanguage.googleapis.com",
        default_model: "gemini-live-2.5-flash-preview",
        api_key_env: "GEMINI_API_KEY",
        requires_key: true,
    },
    ProviderPreset {
        id: "ollama",
        label: "Ollama (本地)",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:11434/v1",
        default_model: "qwen2.5vl:7b",
        api_key_env: "",
        requires_key: false,
    },
    ProviderPreset {
        id: "lmstudio",
        label: "LM Studio (本地)",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:1234/v1",
        default_model: "qwen2.5-vl-7b-instruct",
        api_key_env: "",
        requires_key: false,
    },
    ProviderPreset {
        id: "custom",
        label: "自定义 OpenAI 兼容",
        kind: LlmProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8000/v1",
        default_model: "gpt-4o-mini",
        api_key_env: "LANDDIVE_LLM_API_KEY",
        requires_key: false,
    },
    ProviderPreset {
        id: "skydive",
        label: "OpenAI Skydive (WebRTC)",
        kind: LlmProviderKind::Skydive,
        base_url: "",
        default_model: "",
        api_key_env: "",
        requires_key: false,
    },
];

/// Lookup a provider preset by canonical id (case-insensitive) or common alias.
pub fn find_preset(id: &str) -> Option<&'static ProviderPreset> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(preset) = PROVIDER_PRESETS
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(trimmed))
    {
        return Some(preset);
    }
    let alias = match trimmed.to_ascii_lowercase().as_str() {
        "claude" => "anthropic",
        "google" | "google-gemini" => "gemini",
        "live" | "gemini_live" | "gemini-stream" | "screen-stream" => "gemini-live",
        "dashscope" | "tongyi" => "qwen",
        "zhipu" | "bigmodel" => "glm",
        "lm-studio" | "lm_studio" => "lmstudio",
        "webrtc" | "chatgpt" => "skydive",
        _ => return None,
    };
    PROVIDER_PRESETS.iter().find(|p| p.id == alias)
}

/// Check whether an HTTP(S)/WS(S) URL targets the local loopback interface.
pub(crate) fn is_loopback_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("wss://"))
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    // Strip optional userinfo (`user:pass@host`).
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    let lower = host.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "127.0.0.1" | "localhost" | "::1" | "0.0.0.0"
    ) || lower.starts_with("127.")
}

fn validate_http_url(url: &str, field: &str) -> Result<()> {
    validate_endpoint_url(url, field, false)
}

fn validate_endpoint_url(url: &str, field: &str, allow_ws: bool) -> Result<()> {
    let trimmed = url.trim();
    let valid_scheme = trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || (allow_ws && (trimmed.starts_with("ws://") || trimmed.starts_with("wss://")));
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 1024
            && !trimmed.chars().any(char::is_control)
            && valid_scheme,
        if allow_ws {
            "{field} must be a valid http(s):// or ws(s):// URL"
        } else {
            "{field} must be a valid http:// or https:// URL"
        }
    );
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .or_else(|| trimmed.strip_prefix("ws://"))
        .or_else(|| trimmed.strip_prefix("wss://"))
        .unwrap_or_default();
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    ensure!(!host.is_empty(), "{field} is missing a host");
    Ok(())
}

fn validate_env_name(name: &str, field: &str) -> Result<()> {
    let trimmed = name.trim();
    ensure!(
        trimmed.len() <= 128
            && !trimmed
                .chars()
                .any(|c| c.is_control() || c.is_whitespace()),
        "{field} must be a valid environment variable name without whitespace"
    );
    Ok(())
}

/// Optional dedicated vision grounder model configuration for dual-model coordinate localization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GrounderConfig {
    pub enabled: bool,
    pub provider: LlmProviderKind,
    pub preset: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub api_key_env: String,
}

impl Default for GrounderConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: LlmProviderKind::OpenAiCompatible,
            preset: "ollama".to_owned(),
            base_url: "http://127.0.0.1:11434/v1".to_owned(),
            model: "qwen2.5vl:7b".to_owned(),
            api_key: String::new(),
            api_key_env: String::new(),
        }
    }
}

impl GrounderConfig {
    /// Populate grounder provider, base URL, default model, and API key env from a non-Skydive preset.
    pub fn apply_preset(&mut self, preset_id: &str) {
        if let Some(preset) = find_preset(preset_id)
            && !matches!(
                preset.kind,
                LlmProviderKind::Skydive | LlmProviderKind::GeminiLive
            )
        {
            self.preset = preset.id.to_owned();
            self.provider = preset.kind;
            self.base_url = preset.base_url.to_owned();
            self.model = preset.default_model.to_owned();
            self.api_key_env = preset.api_key_env.to_owned();
        }
    }

    /// Whether this grounder configuration requires a non-empty API key before calling the API.
    pub fn requires_api_key(&self) -> bool {
        !is_loopback_url(&self.base_url)
    }

    /// Resolve grounder API key from explicit config first, then from the configured environment variable.
    pub fn resolve_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|name| env::var(name).ok())
    }

    pub(crate) fn resolve_api_key_with<F>(&self, lookup: F) -> Option<String>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let direct = self.api_key.trim();
        if !direct.is_empty() {
            return Some(direct.to_owned());
        }
        let env_name = self.api_key_env.trim();
        if !env_name.is_empty()
            && let Some(val) = lookup(env_name)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        None
    }

    /// Return true when the grounder is enabled and has enough configuration to run localization requests.
    pub fn is_ready(&self) -> bool {
        self.is_ready_with(|name| env::var(name).ok())
    }

    pub(crate) fn is_ready_with<F>(&self, lookup: F) -> bool
    where
        F: FnOnce(&str) -> Option<String>,
    {
        self.enabled
            && !matches!(
                self.provider,
                LlmProviderKind::Skydive | LlmProviderKind::GeminiLive
            )
            && !self.base_url.trim().is_empty()
            && !self.model.trim().is_empty()
            && (!self.requires_api_key() || self.resolve_api_key_with(lookup).is_some())
    }

    /// Convert this grounder config into a single-step `LlmConfig` suitable for `LlmClient`.
    pub fn to_llm_config(&self) -> LlmConfig {
        LlmConfig {
            provider: self.provider,
            preset: self.preset.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            api_key_env: self.api_key_env.clone(),
            agent_mode: AgentMode::Drive,
            uia_enabled: false,
            instant_commands: false,
            max_steps: 1,
            step_delay_ms: 0,
            temperature: 0.0,
            max_image_width: 1280,
            confirm_dangerous: false,
            system_prompt: String::new(),
            grounder: None,
            realtime_game_mode: false,
            coordinate_grid: false,
            stream_fps: 1.0,
            frame_diff_threshold: 0.0,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.api_key.chars().any(char::is_control),
            "Grounder api_key must not contain control characters"
        );
        validate_env_name(&self.api_key_env, "Grounder api_key_env")?;
        if self.enabled {
            ensure!(
                !matches!(
                    self.provider,
                    LlmProviderKind::Skydive | LlmProviderKind::GeminiLive
                ),
                "Grounder provider cannot be skydive or gemini-live"
            );
            validate_http_url(&self.base_url, "Grounder base_url")?;
            let model = self.model.trim();
            ensure!(
                !model.is_empty() && model.len() <= 256 && !model.chars().any(char::is_control),
                "Grounder model must be non-empty single-line text up to 256 characters"
            );
        }
        Ok(())
    }
}

/// Persistent and runtime configuration for the multi-LLM visual agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    pub provider: LlmProviderKind,
    pub preset: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub api_key_env: String,
    pub agent_mode: AgentMode,
    pub uia_enabled: bool,
    pub instant_commands: bool,
    pub max_steps: u32,
    pub step_delay_ms: u64,
    pub temperature: f32,
    pub max_image_width: u32,
    pub confirm_dangerous: bool,
    pub system_prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grounder: Option<GrounderConfig>,
    /// Low-latency real-time / game mode: skips UIA tree walk, keeps a 2-frame visual trail,
    /// allows multi-action combos per turn, overlays pixel grid, and suppresses in-game keyword
    /// false-positive confirmation popups.
    pub realtime_game_mode: bool,
    /// Overlay lightweight pixel coordinate grid & ruler labels on sent screenshots (0 extra tokens).
    pub coordinate_grid: bool,
    /// Screen-share frame push cadence in FPS for live streaming providers (0.2..=5.0).
    pub stream_fps: f32,
    /// Zero-model local frame-difference threshold (0.0..=0.5; 0.0 disables change gating).
    pub frame_diff_threshold: f32,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: LlmProviderKind::OpenAiCompatible,
            preset: "openai".to_owned(),
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "gpt-4o".to_owned(),
            api_key: String::new(),
            api_key_env: "OPENAI_API_KEY".to_owned(),
            agent_mode: AgentMode::Drive,
            uia_enabled: true,
            instant_commands: true,
            // 0 = unlimited steps; let the model decide when the goal is complete (double-Esc stops).
            max_steps: 0,
            step_delay_ms: 250,
            temperature: 0.1,
            max_image_width: 1280,
            confirm_dangerous: true,
            system_prompt: String::new(),
            grounder: None,
            realtime_game_mode: false,
            coordinate_grid: false,
            stream_fps: 1.0,
            frame_diff_threshold: 0.015,
        }
    }
}

impl LlmConfig {
    pub fn is_skydive(&self) -> bool {
        self.provider == LlmProviderKind::Skydive
    }

    /// True when the active provider streams live screen frames over a persistent WebSocket.
    pub fn is_live_stream(&self) -> bool {
        self.provider == LlmProviderKind::GeminiLive
    }

    /// Effective UIA capture toggle (automatically bypassed in real-time game mode to cut latency).
    pub fn effective_uia_enabled(&self) -> bool {
        self.uia_enabled && !self.realtime_game_mode
    }

    /// Effective pixel coordinate grid toggle (enabled explicitly or via real-time game mode).
    pub fn effective_coordinate_grid(&self) -> bool {
        self.coordinate_grid || self.realtime_game_mode
    }

    /// Effective inter-step pause in milliseconds (clamped low in real-time game mode).
    pub fn effective_step_delay_ms(&self) -> u64 {
        if self.realtime_game_mode {
            self.step_delay_ms.min(80)
        } else {
            self.step_delay_ms
        }
    }

    /// Whether this configuration requires a non-empty API key before connecting.
    pub fn requires_api_key(&self) -> bool {
        if self.is_skydive() {
            return false;
        }
        if is_loopback_url(&self.base_url) {
            return false;
        }
        true
    }

    /// Resolve API key from explicit config first, then from the configured environment variable.
    pub fn resolve_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|name| env::var(name).ok())
    }

    pub(crate) fn resolve_api_key_with<F>(&self, lookup: F) -> Option<String>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        let direct = self.api_key.trim();
        if !direct.is_empty() {
            return Some(direct.to_owned());
        }
        let env_name = self.api_key_env.trim();
        if !env_name.is_empty()
            && let Some(val) = lookup(env_name)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        None
    }

    /// Return a human-readable, non-secret description of where the API key comes from.
    /// Never returns the actual secret value.
    pub fn api_key_source(&self) -> String {
        self.api_key_source_with(|name| env::var(name).ok())
    }

    pub(crate) fn api_key_source_with<F>(&self, lookup: F) -> String
    where
        F: FnOnce(&str) -> Option<String>,
    {
        if self.is_skydive() {
            return "none (local)".to_owned();
        }
        if !self.api_key.trim().is_empty() {
            return "config".to_owned();
        }
        let env_name = self.api_key_env.trim();
        if !env_name.is_empty()
            && lookup(env_name).is_some_and(|v| !v.trim().is_empty())
        {
            return format!("env:{env_name}");
        }
        if !self.requires_api_key() {
            return "none (local)".to_owned();
        }
        "missing".to_owned()
    }

    /// Return true when the provider has enough configuration to attempt a session.
    pub fn is_ready(&self) -> bool {
        self.is_ready_with(|name| env::var(name).ok())
    }

    pub(crate) fn is_ready_with<F>(&self, lookup: F) -> bool
    where
        F: FnOnce(&str) -> Option<String>,
    {
        if self.is_skydive() {
            return true;
        }
        !self.base_url.trim().is_empty()
            && !self.model.trim().is_empty()
            && (!self.requires_api_key() || self.resolve_api_key_with(lookup).is_some())
    }

    /// Short label suitable for status bars and model chips.
    pub fn display_label(&self) -> String {
        if self.is_skydive() {
            return "Skydive (WebRTC)".to_owned();
        }
        let vendor = find_preset(&self.preset)
            .filter(|p| p.kind == self.provider)
            .map(|p| p.label)
            .unwrap_or_else(|| self.provider.label());
        let model = self.model.trim();
        if model.is_empty() {
            vendor.to_owned()
        } else {
            format!("{vendor} · {model}")
        }
    }

    /// Populate provider kind, base URL, default model, and API key env from a preset.
    pub fn apply_preset(&mut self, preset_id: &str) {
        if let Some(preset) = find_preset(preset_id) {
            self.preset = preset.id.to_owned();
            self.provider = preset.kind;
            self.base_url = preset.base_url.to_owned();
            self.model = preset.default_model.to_owned();
            self.api_key_env = preset.api_key_env.to_owned();
        }
    }

    /// Switch the wire protocol while keeping `preset`, `base_url`, and `model` consistent.
    /// Prevents stale `"skydive"` or incompatible preset defaults from blocking validation.
    pub fn set_provider(&mut self, kind: LlmProviderKind) {
        if kind == LlmProviderKind::Skydive {
            self.apply_preset("skydive");
            return;
        }
        let was_skydive = self.is_skydive() || self.preset.eq_ignore_ascii_case("skydive");
        let preset_mismatch = find_preset(&self.preset).is_some_and(|p| p.kind != kind);
        self.provider = kind;
        if was_skydive || preset_mismatch || self.base_url.trim().is_empty() {
            let default_preset = match kind {
                LlmProviderKind::OpenAiCompatible => "openai",
                LlmProviderKind::Anthropic => "anthropic",
                LlmProviderKind::Gemini => "gemini",
                LlmProviderKind::GeminiLive => "gemini-live",
                LlmProviderKind::Skydive => "skydive",
            };
            if let Some(preset) = find_preset(default_preset) {
                if was_skydive || self.base_url.trim().is_empty() {
                    self.base_url = preset.base_url.to_owned();
                    self.preset = preset.id.to_owned();
                } else {
                    self.preset = if kind == LlmProviderKind::OpenAiCompatible {
                        "custom".to_owned()
                    } else {
                        preset.id.to_owned()
                    };
                }
                if was_skydive || self.model.trim().is_empty() {
                    self.model = preset.default_model.to_owned();
                }
                if was_skydive || self.api_key_env.trim().is_empty() {
                    self.api_key_env = preset.api_key_env.to_owned();
                }
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_steps <= 2000,
            "LLM max_steps must be 0 (unlimited) or between 1 and 2000"
        );
        ensure!(
            self.step_delay_ms <= 30_000,
            "LLM step_delay_ms must be at most 30000 ms"
        );
        ensure!(
            self.temperature.is_finite() && (0.0..=2.0).contains(&self.temperature),
            "LLM temperature must be between 0.0 and 2.0"
        );
        ensure!(
            (320..=4096).contains(&self.max_image_width),
            "LLM max_image_width must be between 320 and 4096 pixels"
        );
        ensure!(
            self.stream_fps.is_finite() && (0.2..=5.0).contains(&self.stream_fps),
            "LLM stream_fps must be between 0.2 and 5.0 FPS"
        );
        ensure!(
            self.frame_diff_threshold.is_finite()
                && (0.0..=0.5).contains(&self.frame_diff_threshold),
            "LLM frame_diff_threshold must be between 0.0 and 0.5"
        );
        ensure!(
            self.system_prompt.len() <= 32 * 1024 && !self.system_prompt.contains('\0'),
            "LLM system_prompt must be valid text up to 32 KiB"
        );
        ensure!(
            !self.api_key.chars().any(char::is_control),
            "LLM api_key must not contain control characters"
        );
        validate_env_name(&self.api_key_env, "LLM api_key_env")?;
        if !self.is_skydive() {
            validate_endpoint_url(&self.base_url, "LLM base_url", self.is_live_stream())?;
            let model = self.model.trim();
            ensure!(
                !model.is_empty() && model.len() <= 256 && !model.chars().any(char::is_control),
                "LLM model must be non-empty single-line text up to 256 characters"
            );
        }
        if let Some(grounder) = &self.grounder {
            grounder.validate()?;
        }
        Ok(())
    }
}

/// Optional Speech-to-Text configuration (Windows offline SAPI or Whisper-compatible API).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SttConfig {
    pub enabled: bool,
    pub backend: SttBackendKind,
    pub preset: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub api_key_env: String,
    pub language: String,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: SttBackendKind::WindowsNative,
            preset: "windows-native".to_owned(),
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "whisper-1".to_owned(),
            api_key: String::new(),
            api_key_env: "OPENAI_API_KEY".to_owned(),
            language: "zh".to_owned(),
        }
    }
}

impl SttConfig {
    /// Populate STT backend, base URL, default model, and API key env from a preset.
    pub fn apply_preset(&mut self, preset_id: &str) {
        if let Some(preset) = find_stt_preset(preset_id) {
            self.preset = preset.id.to_owned();
            self.backend = preset.backend;
            self.base_url = preset.base_url.to_owned();
            self.model = preset.default_model.to_owned();
            self.api_key_env = preset.api_key_env.to_owned();
        }
    }

    /// Whether this STT configuration requires a non-empty API key before transcribing.
    pub fn requires_api_key(&self) -> bool {
        if self.backend == SttBackendKind::WindowsNative {
            return false;
        }
        !is_loopback_url(&self.base_url)
    }

    /// Short label suitable for status bars, probe output, and preset summaries.
    pub fn display_label(&self) -> String {
        if self.backend == SttBackendKind::WindowsNative {
            return self.backend.label().to_owned();
        }
        let vendor = find_stt_preset(&self.preset)
            .filter(|p| p.backend == self.backend)
            .map(|p| p.label)
            .unwrap_or_else(|| self.backend.label());
        let model = self.model.trim();
        if model.is_empty() {
            vendor.to_owned()
        } else {
            format!("{vendor} · {model}")
        }
    }

    /// Return true when the configured STT backend has enough settings to attempt transcription.
    pub fn is_ready(&self) -> bool {
        self.is_ready_with(|name| env::var(name).ok())
    }

    pub(crate) fn is_ready_with<F>(&self, lookup: F) -> bool
    where
        F: Fn(&str) -> Option<String>,
    {
        if self.backend == SttBackendKind::WindowsNative {
            return true;
        }
        if self.base_url.trim().is_empty() || self.model.trim().is_empty() {
            return false;
        }
        if !self.requires_api_key() {
            return true;
        }
        if !self.api_key.trim().is_empty() {
            return true;
        }
        let env_name = self.api_key_env.trim();
        !env_name.is_empty() && lookup(env_name).is_some_and(|v| !v.trim().is_empty())
    }

    /// Resolve STT API key from STT config, STT env var, or fallback to LLM config key.
    pub fn resolve_api_key(&self, llm: &LlmConfig) -> Option<String> {
        self.resolve_api_key_with(llm, |name| env::var(name).ok())
    }

    pub(crate) fn resolve_api_key_with<F>(&self, llm: &LlmConfig, lookup: F) -> Option<String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let direct = self.api_key.trim();
        if !direct.is_empty() {
            return Some(direct.to_owned());
        }
        let env_name = self.api_key_env.trim();
        if !env_name.is_empty()
            && let Some(val) = lookup(env_name)
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        llm.resolve_api_key_with(lookup)
    }

    pub fn validate(&self) -> Result<()> {
        match self.backend {
            SttBackendKind::WindowsNative => {
                // Skip required URL check for offline Windows speech; still reject malformed non-empty URLs.
                if !self.base_url.trim().is_empty() {
                    validate_http_url(&self.base_url, "STT base_url")?;
                }
                let model = self.model.trim();
                ensure!(
                    model.len() <= 128 && !model.chars().any(char::is_control),
                    "STT model must be single-line text up to 128 characters"
                );
            }
            SttBackendKind::OpenAiCompatible => {
                validate_http_url(&self.base_url, "STT base_url")?;
                let model = self.model.trim();
                ensure!(
                    !model.is_empty() && model.len() <= 128 && !model.chars().any(char::is_control),
                    "STT model must be non-empty single-line text up to 128 characters"
                );
            }
        }
        ensure!(
            self.language.len() <= 32 && !self.language.chars().any(char::is_control),
            "STT language must be single-line text up to 32 characters"
        );
        ensure!(
            !self.api_key.chars().any(char::is_control),
            "STT api_key must not contain control characters"
        );
        validate_env_name(&self.api_key_env, "STT api_key_env")?;
        Ok(())
    }
}

/// Replace an explicit secret and common API token patterns (`Bearer ...`, `sk-...`, `nvapi-...`,
/// `AIza...`, `gsk_...`, `xai-...`, `x-api-key: ...`, `key=...`) with `[REDACTED]`.
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_owned();
    if let Some(raw_secret) = secret.map(str::trim).filter(|s| !s.is_empty()) {
        out = out.replace(raw_secret, "[REDACTED]");
    }
    out = redact_after_prefix_ci(&out, "bearer ");
    out = redact_after_prefix_ci(&out, "basic ");
    out = redact_after_prefix_ci(&out, "x-api-key:");
    out = redact_after_prefix_ci(&out, "x-goog-api-key:");
    out = redact_query_param_ci(&out, "key=");
    out = redact_query_param_ci(&out, "api_key=");
    out = redact_token_prefix(&out, "sk-", 6);
    out = redact_token_prefix(&out, "nvapi-", 8);
    out = redact_token_prefix(&out, "AIza", 8);
    out = redact_token_prefix(&out, "gsk_", 8);
    out = redact_token_prefix(&out, "xai-", 8);
    out = redact_token_prefix(&out, "hf_", 8);
    out = redact_token_prefix(&out, "ghp_", 8);
    out = redact_token_prefix(&out, "github_pat_", 8);
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn is_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric() && bytes[idx - 1] != b'_'
}

fn redact_after_prefix_ci(input: &str, prefix_lower: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let plen = prefix_lower.len();
    let mut result = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if i + plen <= bytes.len()
            && &lower_bytes[i..i + plen] == prefix_lower.as_bytes()
            && is_boundary_before(bytes, i)
        {
            result.push_str(&input[i..i + plen]);
            i += plen;
            // Preserve spaces between header colon and token value.
            while i < bytes.len() && bytes[i] == b' ' {
                result.push(' ');
                i += 1;
            }
            if input[i..].starts_with("[REDACTED]") {
                result.push_str("[REDACTED]");
                i += "[REDACTED]".len();
                continue;
            }
            let start = i;
            while i < bytes.len() && is_token_char(bytes[i]) {
                i += 1;
            }
            if i > start {
                result.push_str("[REDACTED]");
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

fn redact_query_param_ci(input: &str, param_lower: &str) -> String {
    let bytes = input.as_bytes();
    let lower = input.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let plen = param_lower.len();
    let mut result = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if i + plen <= bytes.len()
            && &lower_bytes[i..i + plen] == param_lower.as_bytes()
            && (i == 0 || matches!(bytes[i - 1], b'?' | b'&' | b' ' | b'"' | b'\''))
        {
            result.push_str(&input[i..i + plen]);
            i += plen;
            if input[i..].starts_with("[REDACTED]") {
                result.push_str("[REDACTED]");
                i += "[REDACTED]".len();
                continue;
            }
            let start = i;
            while i < bytes.len() && is_token_char(bytes[i]) {
                i += 1;
            }
            if i > start {
                result.push_str("[REDACTED]");
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            result.push(ch);
            i += ch.len_utf8();
        }
    }
    result
}

fn redact_token_prefix(input: &str, prefix: &str, min_suffix_len: usize) -> String {
    let bytes = input.as_bytes();
    let pbytes = prefix.as_bytes();
    let plen = pbytes.len();
    let mut result = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if i + plen <= bytes.len()
            && &bytes[i..i + plen] == pbytes
            && is_boundary_before(bytes, i)
        {
            let mut end = i + plen;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(bytes[end], b'-' | b'_' | b'.'))
            {
                end += 1;
            }
            if end - (i + plen) >= min_suffix_len {
                result.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        result.push(ch);
        i += ch.len_utf8();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_cover_all_required_vendors_and_apply_cleanly() {
        let required = [
            "openai",
            "deepseek",
            "qwen",
            "glm",
            "siliconflow",
            "openrouter",
            "anthropic",
            "gemini",
            "gemini-live",
            "ollama",
            "lmstudio",
            "custom",
            "skydive",
        ];
        for id in required {
            let preset = find_preset(id).unwrap_or_else(|| panic!("missing preset: {id}"));
            assert_eq!(preset.id, id);

            let mut cfg = LlmConfig::default();
            cfg.apply_preset(id);
            assert_eq!(cfg.preset, id);
            assert_eq!(cfg.provider, preset.kind);
            assert_eq!(cfg.base_url, preset.base_url);
            assert_eq!(cfg.model, preset.default_model);
            assert_eq!(cfg.api_key_env, preset.api_key_env);
            cfg.validate()
                .unwrap_or_else(|e| panic!("preset {id} failed validate: {e:#}"));
        }

        // Verify alias lookup and loose provider parsing.
        assert_eq!(find_preset("claude").unwrap().id, "anthropic");
        assert_eq!(find_preset("dashscope").unwrap().id, "qwen");
        assert_eq!(find_preset("lm-studio").unwrap().id, "lmstudio");
        assert_eq!(
            LlmProviderKind::parse_loose("claude"),
            Some(LlmProviderKind::Anthropic)
        );
        assert_eq!(
            LlmProviderKind::parse_loose("google"),
            Some(LlmProviderKind::Gemini)
        );
        assert_eq!(
            LlmProviderKind::parse_loose("deepseek"),
            Some(LlmProviderKind::OpenAiCompatible)
        );
        assert_eq!(
            LlmProviderKind::parse_loose("skydive"),
            Some(LlmProviderKind::Skydive)
        );
        assert_eq!(
            LlmProviderKind::parse_loose("gemini-live"),
            Some(LlmProviderKind::GeminiLive)
        );
        assert_eq!(find_preset("live").unwrap().id, "gemini-live");
        assert_eq!(LlmConfig::default().max_steps, 0);
        let mut live_cfg = LlmConfig::default();
        live_cfg.apply_preset("gemini-live");
        live_cfg.realtime_game_mode = true;
        live_cfg.stream_fps = 1.5;
        live_cfg.frame_diff_threshold = 0.02;
        assert!(live_cfg.is_live_stream());
        assert!(!live_cfg.effective_uia_enabled());
        assert!(live_cfg.effective_coordinate_grid());
        live_cfg.validate().unwrap();
        assert_eq!(LlmProviderKind::parse_loose("unknown-vendor"), None);
    }

    #[test]
    fn api_key_resolution_and_source_never_leak_secret() {
        let mut cfg = LlmConfig::default();
        assert!(cfg.requires_api_key());
        assert_eq!(cfg.api_key_source_with(|_| None), "missing");
        assert!(!cfg.is_ready_with(|_| None));

        // Env var resolution
        let fake_env_key = concat!("sk-", "env123456");
        let source = cfg.api_key_source_with(|k| (k == "OPENAI_API_KEY").then(|| fake_env_key.into()));
        assert_eq!(source, "env:OPENAI_API_KEY");
        assert!(!source.contains("env123456"));
        assert!(cfg.is_ready_with(|k| (k == "OPENAI_API_KEY").then(|| fake_env_key.into())));

        // Explicit config key overrides env
        let fake_direct_key = concat!("sk-", "direct-key-999");
        cfg.api_key = fake_direct_key.to_owned();
        let src2 = cfg.api_key_source_with(|_| Some(fake_env_key.into()));
        assert_eq!(src2, "config");
        assert!(!src2.contains("direct-key"));
        assert_eq!(
            cfg.resolve_api_key_with(|_| Some(fake_env_key.into())).as_deref(),
            Some(fake_direct_key)
        );

        // Local loopback URL requires no key
        let mut local = LlmConfig::default();
        local.apply_preset("ollama");
        assert!(!local.requires_api_key());
        assert_eq!(local.api_key_source_with(|_| None), "none (local)");
        assert!(local.is_ready_with(|_| None));

        // Even with OpenAI preset, loopback base_url requires no key (e.g. local mock server)
        let mock = LlmConfig {
            base_url: "http://127.0.0.1:9999/v1".to_owned(),
            ..LlmConfig::default()
        };
        assert!(!mock.requires_api_key());
    }

    #[test]
    fn redact_secret_scrubs_explicit_and_pattern_tokens() {
        let sk_tok = concat!("sk-", "proj-abcdef123456");
        let g_tok = concat!("AIza", "SyDummyKey12345678");
        let raw = format!(
            "HTTP 401: invalid key test-secret, Authorization: Bearer abc.def_123, {sk_tok}, {g_tok}, url=https://x?key=my_google_key&foo=bar"
        );
        let clean = redact_secret(&raw, Some("test-secret"));
        assert!(!clean.contains("test-secret"), "{clean}");
        assert!(!clean.contains("abc.def_123"), "{clean}");
        assert!(!clean.contains(sk_tok), "{clean}");
        assert!(!clean.contains(g_tok), "{clean}");
        assert!(!clean.contains("my_google_key"), "{clean}");
        assert!(clean.contains("Bearer [REDACTED]"), "{clean}");
        assert!(clean.contains("?key=[REDACTED]&foo=bar"), "{clean}");
    }

    #[test]
    fn stt_config_falls_back_to_llm_api_key_and_validates() {
        let llm = LlmConfig {
            api_key: "llm-fallback-key".to_owned(),
            ..LlmConfig::default()
        };
        let stt = SttConfig::default();
        stt.validate().unwrap();
        assert_eq!(
            stt.resolve_api_key_with(&llm, |_| None).as_deref(),
            Some("llm-fallback-key")
        );

        let mut custom_stt = SttConfig {
            api_key: "stt-own-key".to_owned(),
            ..SttConfig::default()
        };
        assert_eq!(
            custom_stt.resolve_api_key_with(&llm, |_| None).as_deref(),
            Some("stt-own-key")
        );
        custom_stt.base_url = "ftp://invalid".to_owned();
        assert!(custom_stt.validate().is_err());
    }

    #[test]
    fn toml_round_trip_preserves_defaults_and_rejects_unknown_fields() {
        let cfg = LlmConfig::default();
        let serialized = toml::to_string(&cfg).unwrap();
        assert!(
            serialized.contains("provider = \"openai-compatible\""),
            "unexpected serialized provider: {serialized}"
        );
        let parsed: LlmConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, cfg);

        let legacy: LlmConfig = toml::from_str("provider = \"open-ai-compatible\"").unwrap();
        assert_eq!(legacy.provider, LlmProviderKind::OpenAiCompatible);

        let bad: std::result::Result<LlmConfig, _> = toml::from_str("bogus_field = 1");
        assert!(bad.is_err());
    }

    #[test]
    fn stt_presets_and_backend_kind_work_cleanly() {
        let required = [
            "windows-native",
            "whisper-local",
            "siliconflow",
            "groq",
            "openai",
        ];
        assert_eq!(STT_PRESETS.len(), required.len());
        for id in required {
            let preset = find_stt_preset(id).unwrap_or_else(|| panic!("missing stt preset: {id}"));
            assert_eq!(preset.id, id);

            let mut stt = SttConfig::default();
            stt.apply_preset(id);
            assert_eq!(stt.preset, id);
            assert_eq!(stt.backend, preset.backend);
            assert_eq!(stt.base_url, preset.base_url);
            assert_eq!(stt.model, preset.default_model);
            assert_eq!(stt.api_key_env, preset.api_key_env);
            assert_eq!(stt.requires_api_key(), preset.requires_key);
            stt.validate()
                .unwrap_or_else(|e| panic!("stt preset {id} failed validate: {e:#}"));
        }

        assert_eq!(
            SttBackendKind::WindowsNative.label(),
            "Windows 原生离线 (免费)"
        );
        assert_eq!(SttBackendKind::OpenAiCompatible.label(), "Whisper 兼容接口");
        assert_eq!(
            SttBackendKind::parse_loose("windows"),
            Some(SttBackendKind::WindowsNative)
        );
        assert_eq!(
            SttBackendKind::parse_loose("openai-compatible"),
            Some(SttBackendKind::OpenAiCompatible)
        );
        assert_eq!(SttBackendKind::parse_loose("unknown"), None);

        // WindowsNative requires no key and is ready immediately even with empty base_url.
        let mut native = SttConfig::default();
        native.apply_preset("windows-native");
        assert!(native.base_url.is_empty());
        assert!(!native.requires_api_key());
        assert!(native.is_ready_with(|_| None));
        assert_eq!(native.display_label(), "Windows 原生离线 (免费)");

        // Local whisper.cpp requires no key and is ready immediately.
        let mut local = SttConfig::default();
        local.apply_preset("whisper-local");
        assert!(!local.requires_api_key());
        assert!(local.is_ready_with(|_| None));
        assert!(local.display_label().contains("whisper-1"));

        // Cloud preset requires API key.
        let mut groq = SttConfig::default();
        groq.apply_preset("groq");
        assert!(groq.requires_api_key());
        assert!(!groq.is_ready_with(|_| None));
        assert!(groq.is_ready_with(|k| (k == "GROQ_API_KEY").then(|| "gsk_demo".into())));
        groq.base_url = String::new();
        assert!(groq.validate().is_err());

        // TOML round-trip for SttConfig with new backend/preset fields and legacy fallback.
        let serialized = toml::to_string(&local).unwrap();
        assert!(
            serialized.contains("backend = \"openai-compatible\""),
            "unexpected serialized backend: {serialized}"
        );
        let parsed: SttConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, local);

        let legacy: SttConfig = toml::from_str("enabled = true\nlanguage = \"en\"\n").unwrap();
        assert_eq!(legacy.backend, SttBackendKind::WindowsNative);
        assert_eq!(legacy.preset, "windows-native");
    }

    #[test]
    fn grounder_config_presets_validation_and_llm_conversion() {
        let mut g = GrounderConfig::default();
        assert!(!g.enabled);
        assert_eq!(g.provider, LlmProviderKind::OpenAiCompatible);
        assert_eq!(g.preset, "ollama");
        assert_eq!(g.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(g.model, "qwen2.5vl:7b");
        assert!(!g.requires_api_key());
        assert!(!g.is_ready_with(|_| None));
        g.validate().unwrap();

        // Disabled grounder skips base_url/model/provider validation.
        g.base_url = "not-a-url".into();
        g.validate().unwrap();

        // Enabling triggers strict validation.
        g.enabled = true;
        assert!(g.validate().is_err());

        g.apply_preset("ollama");
        g.validate().unwrap();
        assert!(g.is_ready_with(|_| None));

        // Skydive preset is ignored by apply_preset and rejected if set manually when enabled.
        g.apply_preset("skydive");
        assert_eq!(g.provider, LlmProviderKind::OpenAiCompatible);
        g.provider = LlmProviderKind::Skydive;
        assert!(g.validate().is_err());

        // Cloud preset requires API key.
        g.apply_preset("siliconflow");
        assert!(g.requires_api_key());
        assert!(!g.is_ready_with(|_| None));
        assert!(g.is_ready_with(|k| (k == "SILICONFLOW_API_KEY").then(|| "sk-test".into())));
        g.api_key = "direct-grounder-key".into();
        assert_eq!(
            g.resolve_api_key_with(|_| None).as_deref(),
            Some("direct-grounder-key")
        );
        g.validate().unwrap();

        let converted = g.to_llm_config();
        assert_eq!(converted.provider, g.provider);
        assert_eq!(converted.base_url, g.base_url);
        assert_eq!(converted.model, g.model);
        assert_eq!(converted.api_key, g.api_key);
        assert!(!converted.instant_commands);
        assert!(converted.grounder.is_none());
        converted.validate().unwrap();

        // LlmConfig with grounder round-trips through TOML and validates nested grounder.
        let mut llm = LlmConfig {
            instant_commands: false,
            grounder: Some(g.clone()),
            ..LlmConfig::default()
        };
        llm.validate().unwrap();
        let serialized = toml::to_string(&llm).unwrap();
        let parsed: LlmConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, llm);

        llm.grounder.as_mut().unwrap().model = String::new();
        assert!(llm.validate().is_err());
    }
}
