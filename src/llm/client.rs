//! Multi-protocol vision LLM HTTP client (OpenAI-compatible, Anthropic, Gemini)
//! and JPEG screenshot resizing/scaling helpers.
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use image::{
    ExtendedColorType, GenericImageView, codecs::jpeg::JpegEncoder, imageops::FilterType,
};
use reqwest::{Client, StatusCode, header::HeaderMap};
use serde_json::{Value, json};

use crate::llm::{
    config::{LlmConfig, LlmProviderKind, is_loopback_url, redact_secret},
    prompt::{extract_first_json_value, strip_think_tags},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_TOKENS: u32 = 4096;
const GAME_MODE_MAX_TOKENS: u32 = 1024;
const GROUNDER_MAX_TOKENS: u32 = 512;
const JPEG_RESIZE_QUALITY: u8 = 82;
const MAX_ERROR_BODY_CHARS: usize = 400;
const MAX_RETRY_ATTEMPTS: usize = 3;
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
const MAX_BACKOFF_DELAY: Duration = Duration::from_secs(10);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const VISION_PROBE_SIZE: u32 = 64;

/// Token usage reported by an LLM provider for one turn (or accumulated across a task).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LlmUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
}

impl LlmUsage {
    pub fn total_tokens(self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    pub fn is_empty(self) -> bool {
        self.prompt_tokens == 0 && self.completion_tokens == 0 && self.cached_tokens == 0
    }

    pub fn add_assign(&mut self, other: Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(other.cached_tokens);
    }

    /// Best-effort USD cost estimate based on published per-million-token pricing for `model`.
    /// Cached prompt tokens are discounted by 90% (0.1x input rate).
    pub fn estimate_cost_usd(self, model: &str) -> f64 {
        if self.is_empty() {
            return 0.0;
        }
        let (in_per_1m, out_per_1m) = model_rates_per_million_usd(model);
        let cached = self.cached_tokens.min(self.prompt_tokens);
        let uncached = self.prompt_tokens.saturating_sub(cached);
        (uncached as f64 * in_per_1m
            + cached as f64 * in_per_1m * 0.1
            + self.completion_tokens as f64 * out_per_1m)
            / 1_000_000.0
    }
}

/// Assistant reply text paired with optional token usage metadata from the provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmReply {
    pub text: String,
    pub usage: Option<LlmUsage>,
}

fn model_rates_per_million_usd(model: &str) -> (f64, f64) {
    let raw = model.trim().to_ascii_lowercase();
    let m = raw.rsplit('/').next().unwrap_or(&raw);
    if m.contains("claude-opus") || m.contains("opus-4") {
        (15.0, 75.0)
    } else if m.contains("claude-sonnet") || m.contains("sonnet-4") || m.contains("claude-3-7") {
        (3.0, 15.0)
    } else if m.contains("claude-haiku") || m.contains("haiku") {
        (0.80, 4.0)
    } else if m.contains("gpt-4o-mini") || m.contains("gpt-4.1-mini") {
        (0.15, 0.60)
    } else if m.contains("gpt-5-mini") || m.contains("gpt-5-nano") {
        (0.25, 2.0)
    } else if m == "gpt-5" || m.starts_with("gpt-5-") || m.starts_with("gpt-5.") {
        (1.25, 10.0)
    } else if m.contains("o4-mini") || m.contains("o3-mini") || m.contains("o1-mini") {
        (1.10, 4.40)
    } else if m == "o1" || m.starts_with("o1-") {
        (15.0, 60.0)
    } else if m == "o3" || m.starts_with("o3-") {
        (2.0, 8.0)
    } else if m.contains("gpt-4o") || m.contains("gpt-4.1") {
        (2.50, 10.0)
    } else if m.contains("gemini-2.5-pro") {
        (1.25, 10.0)
    } else if m.contains("gemini-2.5-flash") || m.contains("gemini-2.0-flash") {
        (0.15, 0.60)
    } else if m.contains("qwen-vl-max") || m.contains("qwen2.5-vl-72b") {
        (0.40, 1.20)
    } else if m.contains("qwen") {
        (0.20, 0.60)
    } else if m.contains("glm-4v") {
        (0.70, 0.70)
    } else if m.contains("doubao") {
        (0.40, 1.20)
    } else if m.contains("moonshot") || m.contains("kimi") {
        (1.0, 3.0)
    } else if m.contains("deepseek") {
        (0.30, 0.90)
    } else {
        (1.0, 3.0)
    }
}

/// One turn in the vision conversation sent to an LLM provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmMessage {
    pub role: String,
    pub text: String,
    pub image_jpeg_b64: Option<String>,
}

/// Resized (or pass-through) JPEG screenshot plus coordinate scale factors back to screen pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedImage {
    pub jpeg: Vec<u8>,
    pub sent_width: u32,
    pub sent_height: u32,
    pub scale_x: f64,
    pub scale_y: f64,
}

/// Prepare a captured JPEG screenshot for vision LLM input.
/// Downscales proportionally when wider than `max_width` and computes `scale_x`/`scale_y`
/// mapping model coordinates (in sent image pixels) back to `(screen_w, screen_h)`.
pub fn prepare_jpeg_for_llm(
    jpeg: &[u8],
    screen_w: u32,
    screen_h: u32,
    max_width: u32,
) -> Result<PreparedImage> {
    ensure!(!jpeg.is_empty(), "Empty screenshot JPEG");
    let img = image::load_from_memory(jpeg).context("Failed to decode screenshot image")?;
    let (orig_w, orig_h) = img.dimensions();
    ensure!(orig_w > 0 && orig_h > 0, "Invalid screenshot dimensions");

    let target_screen_w = if screen_w > 0 { screen_w } else { orig_w };
    let target_screen_h = if screen_h > 0 { screen_h } else { orig_h };
    let cap_w = max_width.max(320);

    if orig_w <= cap_w {
        return Ok(PreparedImage {
            jpeg: jpeg.to_vec(),
            sent_width: orig_w,
            sent_height: orig_h,
            scale_x: f64::from(target_screen_w) / f64::from(orig_w),
            scale_y: f64::from(target_screen_h) / f64::from(orig_h),
        });
    }

    let sent_width = cap_w;
    let sent_height = ((u64::from(orig_h) * u64::from(sent_width)) / u64::from(orig_w)).max(1) as u32;
    let resized = img.resize_exact(sent_width, sent_height, FilterType::Triangle);
    let rgb = resized.to_rgb8();

    let mut out = Vec::with_capacity(jpeg.len() / 2);
    let mut encoder = JpegEncoder::new_with_quality(&mut out, JPEG_RESIZE_QUALITY);
    encoder
        .encode(
            rgb.as_raw(),
            sent_width,
            sent_height,
            ExtendedColorType::Rgb8,
        )
        .context("Failed to encode resized JPEG")?;

    Ok(PreparedImage {
        jpeg: out,
        sent_width,
        sent_height,
        scale_x: f64::from(target_screen_w) / f64::from(sent_width),
        scale_y: f64::from(target_screen_h) / f64::from(sent_height),
    })
}

/// Async multi-provider HTTP client for vision chat completions.
#[derive(Clone)]
pub struct LlmClient {
    config: LlmConfig,
    api_key: Option<String>,
    http: Client,
    retry_base_delay: Duration,
    /// Automatically latches to `true` if a provider rejects native `tools` with HTTP 400.
    native_tools_disabled: Arc<AtomicBool>,
}

impl fmt::Debug for LlmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmClient")
            .field("config", &self.config)
            .field(
                "api_key",
                &self.api_key.as_ref().map(|k| {
                    if k.is_empty() {
                        ""
                    } else {
                        "[REDACTED]"
                    }
                }),
            )
            .field("retry_base_delay", &self.retry_base_delay)
            .field(
                "native_tools_disabled",
                &self.native_tools_disabled.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl LlmClient {
    pub fn new(config: LlmConfig) -> Result<Self> {
        ensure!(
            !config.is_skydive(),
            "Skydive provider uses WebRTC signaling instead of LlmClient"
        );
        config.validate()?;
        crate::policy::check_endpoint_allowed(&config.base_url)?;
        let api_key = config.resolve_api_key();
        if config.requires_api_key() && api_key.is_none() {
            let hint = if config.api_key_env.trim().is_empty() {
                "请在设置中填写 API Key（或切换为 Ollama/LM Studio 本地模型）".to_owned()
            } else {
                format!(
                    "缺少 API Key：请在设置中填写 API Key 或设置环境变量 {}",
                    config.api_key_env.trim()
                )
            };
            bail!("{hint}");
        }

        let mut builder = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("landdive/", env!("CARGO_PKG_VERSION")));
        if is_loopback_url(&config.base_url) {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .context("Failed to build LLM HTTP client")?;

        Ok(Self {
            config,
            api_key,
            http,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            native_tools_disabled: Arc::new(AtomicBool::new(false)),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    /// Send a multi-modal vision chat request and return the assistant's text reply.
    pub async fn chat_vision(&self, system: &str, messages: &[LlmMessage]) -> Result<String> {
        Ok(self.chat_vision_with_usage(system, messages).await?.text)
    }

    /// Send a multi-modal vision chat request and return reply text together with token usage.
    pub async fn chat_vision_with_usage(
        &self,
        system: &str,
        messages: &[LlmMessage],
    ) -> Result<LlmReply> {
        let limit = if self.config.realtime_game_mode {
            GAME_MODE_MAX_TOKENS
        } else {
            DEFAULT_MAX_TOKENS
        };
        self.chat_vision_with_limit_and_usage(system, messages, limit)
            .await
    }

    /// Streaming vision chat variant for OpenAI-compatible endpoints (falls back seamlessly to
    /// standard JSON responses for non-SSE providers or gateways that ignore `stream: true`).
    /// Invokes `on_status_preview` as soon as the streamed JSON emits a `"status"` value.
    pub async fn chat_vision_streaming<F>(
        &self,
        system: &str,
        messages: &[LlmMessage],
        on_status_preview: F,
    ) -> Result<String>
    where
        F: FnMut(String),
    {
        Ok(self
            .chat_vision_streaming_with_usage(system, messages, on_status_preview)
            .await?
            .text)
    }

    /// Streaming vision chat variant returning both reply text and optional provider token usage.
    /// Supports OpenAI-compatible, Anthropic Messages (`stream: true`), and Gemini
    /// (`:streamGenerateContent?alt=sse`) SSE streaming, falling back transparently to non-SSE
    /// JSON bodies and automatically stripping native `tools` if a gateway rejects them with HTTP 400.
    pub async fn chat_vision_streaming_with_usage<F>(
        &self,
        system: &str,
        messages: &[LlmMessage],
        mut on_status_preview: F,
    ) -> Result<LlmReply>
    where
        F: FnMut(String),
    {
        let limit = if self.config.realtime_game_mode {
            GAME_MODE_MAX_TOKENS
        } else {
            DEFAULT_MAX_TOKENS
        };
        ensure!(!messages.is_empty(), "LLM request requires at least one message");
        let use_native_tools = self.should_attach_native_tools();
        match self.config.provider {
            LlmProviderKind::OpenAiCompatible => {
                let url = openai_endpoint(&self.config.base_url);
                let mut body = build_openai_request(&self.config, system, messages, limit);
                body["stream"] = json!(true);
                if supports_openai_stream_usage(&self.config.base_url) {
                    body["stream_options"] = json!({ "include_usage": true });
                }
                if use_native_tools {
                    attach_native_desktop_tool(self.config.provider, &mut body);
                }
                let response = self.send_with_tool_fallback(&url, body, use_native_tools).await?;
                self.consume_openai_stream_or_json(response, &mut on_status_preview)
                    .await
            }
            LlmProviderKind::Anthropic => {
                let url = anthropic_endpoint(&self.config.base_url);
                let mut body = build_anthropic_request(&self.config, system, messages, limit);
                body["stream"] = json!(true);
                if use_native_tools {
                    attach_native_desktop_tool(self.config.provider, &mut body);
                }
                let response = self.send_with_tool_fallback(&url, body, use_native_tools).await?;
                self.consume_anthropic_stream_or_json(response, &mut on_status_preview)
                    .await
            }
            LlmProviderKind::Gemini => {
                let url = gemini_stream_endpoint(&self.config.base_url, &self.config.model);
                let mut body = build_gemini_request(&self.config, system, messages, limit);
                if use_native_tools {
                    attach_native_desktop_tool(self.config.provider, &mut body);
                }
                let response = self.send_with_tool_fallback(&url, body, use_native_tools).await?;
                self.consume_gemini_stream_or_json(response, &mut on_status_preview)
                    .await
            }
            LlmProviderKind::GeminiLive => {
                bail!("Gemini Live provider uses WebSocket streaming instead of HTTP chat_vision")
            }
            LlmProviderKind::Skydive => bail!("Skydive provider is not supported by LlmClient"),
        }
    }

    fn should_attach_native_tools(&self) -> bool {
        !self.native_tools_disabled.load(Ordering::Relaxed)
            && supports_native_desktop_tool(self.config.provider, &self.config.base_url)
    }

    /// Send an LLM request with optional native tool definition and reasoning/speed tuning fields.
    /// If the upstream returns HTTP 400 complaining about unsupported `tool`/`function` fields,
    /// transparently strip them, latch the tool downgrade flag on this client, and retry once.
    /// If the upstream returns HTTP 400 complaining about unsupported optional tuning fields
    /// (`reasoning_effort`, `service_tier`, `thinking`, `thinkingConfig`), log a warning, strip
    /// those fields, and retry once.
    async fn send_with_tool_fallback(
        &self,
        url: &str,
        mut body: Value,
        mut attached_tools: bool,
    ) -> Result<reqwest::Response> {
        let mut stripped_tuning = false;
        loop {
            match self.send_with_retry(url, &body).await {
                Ok(resp) => return Ok(resp),
                Err(err) => {
                    let msg = err.to_string();
                    if attached_tools && is_unsupported_tool_http_400(&msg) {
                        self.native_tools_disabled.store(true, Ordering::Relaxed);
                        strip_native_desktop_tool(&mut body);
                        attached_tools = false;
                        continue;
                    }
                    if !stripped_tuning
                        && is_unsupported_tuning_http_400(&msg)
                        && strip_optional_tuning_fields(self.config.provider, &mut body)
                    {
                        stripped_tuning = true;
                        eprintln!(
                            "[LLM] Provider rejected optional reasoning/speed tuning fields (HTTP 400); stripping and retrying once: {msg}"
                        );
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    fn is_sse_response(response: &reqwest::Response) -> bool {
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
    }

    async fn read_json_body(&self, response: reqwest::Response) -> Result<Value> {
        let raw = response.text().await.map_err(|e| {
            let msg = redact_secret(&e.to_string(), self.api_key.as_deref());
            anyhow!("Failed reading LLM response body: {msg}")
        })?;
        serde_json::from_str(&raw).map_err(|e| {
            anyhow!(
                "Invalid JSON response from LLM: {} ({})",
                redact_secret(&e.to_string(), self.api_key.as_deref()),
                truncate_and_redact(&raw, self.api_key.as_deref(), 200)
            )
        })
    }

    async fn consume_openai_stream_or_json<F>(
        &self,
        response: reqwest::Response,
        on_status_preview: &mut F,
    ) -> Result<LlmReply>
    where
        F: FnMut(String),
    {
        if !Self::is_sse_response(&response) {
            // Gateway or mock server returned a standard non-streaming JSON body.
            let parsed = self.read_json_body(response).await?;
            let usage = parse_openai_usage(&parsed);
            let text = parse_openai_response(&parsed).map_err(|e| {
                anyhow!("{}", redact_secret(&e.to_string(), self.api_key.as_deref()))
            })?;
            return Ok(LlmReply { text, usage });
        }

        use futures_util::StreamExt;
        let mut stream = response.bytes_stream();
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut accumulated = String::new();
        let mut accumulated_tool_args = String::new();
        let mut accumulated_reasoning = String::new();
        let mut reported_status = false;
        let mut stream_error: Option<String> = None;
        let mut stream_usage: Option<LlmUsage> = None;

        let mut process_line = |line_bytes: &[u8]| -> Option<String> {
            let line = String::from_utf8_lossy(line_bytes);
            let data = line.trim().strip_prefix("data:")?;
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                return None;
            }
            if let Ok(val) = serde_json::from_str::<Value>(payload) {
                if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
                    let msg = err["message"]
                        .as_str()
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| err.to_string());
                    return Some(msg);
                }
                if let Some(u) = parse_openai_usage(&val) {
                    stream_usage = Some(u);
                }
                if let Some(delta_obj) = val["choices"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(|c| c.get("delta"))
                {
                    if let Some(tool_args) = delta_obj["tool_calls"]
                        .as_array()
                        .and_then(|tc| tc.first())
                        .and_then(|first| first["function"]["arguments"].as_str())
                    {
                        accumulated_tool_args.push_str(tool_args);
                        if !reported_status
                            && let Some(preview) =
                                extract_partial_json_string_field(&accumulated_tool_args, "status")
                        {
                            reported_status = true;
                            on_status_preview(preview);
                        }
                    }
                    if let Some(delta) = delta_obj["content"].as_str() {
                        accumulated.push_str(delta);
                        if !reported_status
                            && let Some(preview) =
                                extract_partial_json_string_field(&accumulated, "status")
                        {
                            reported_status = true;
                            on_status_preview(preview);
                        }
                    }
                    if let Some(reason) = delta_obj["reasoning_content"].as_str() {
                        accumulated_reasoning.push_str(reason);
                    }
                }
            }
            None
        };

        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| {
                let msg = redact_secret(&e.to_string(), self.api_key.as_deref());
                anyhow!("LLM stream interrupted: {msg}")
            })?;
            raw_buf.extend_from_slice(&bytes);
            while let Some(nl) = raw_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = raw_buf.drain(..=nl).collect();
                if let Some(err_msg) = process_line(&line_bytes) {
                    stream_error = Some(err_msg);
                    break;
                }
            }
            if stream_error.is_some() {
                break;
            }
        }
        if stream_error.is_none() && !raw_buf.is_empty() {
            stream_error = process_line(&raw_buf);
        }
        if let Some(err_msg) = stream_error {
            let clean = truncate_and_redact(&err_msg, self.api_key.as_deref(), MAX_ERROR_BODY_CHARS);
            bail!("LLM stream error: {clean}");
        }
        if !accumulated_tool_args.trim().is_empty() {
            return Ok(LlmReply {
                text: accumulated_tool_args,
                usage: stream_usage,
            });
        }
        if accumulated.trim().is_empty() && !accumulated_reasoning.trim().is_empty() {
            return Ok(LlmReply {
                text: accumulated_reasoning,
                usage: stream_usage,
            });
        }
        ensure!(
            !accumulated.trim().is_empty(),
            "Empty streaming response from OpenAI-compatible provider"
        );
        Ok(LlmReply {
            text: accumulated,
            usage: stream_usage,
        })
    }

    async fn consume_anthropic_stream_or_json<F>(
        &self,
        response: reqwest::Response,
        on_status_preview: &mut F,
    ) -> Result<LlmReply>
    where
        F: FnMut(String),
    {
        if !Self::is_sse_response(&response) {
            let parsed = self.read_json_body(response).await?;
            let usage = parse_anthropic_usage(&parsed);
            let text = parse_anthropic_response(&parsed).map_err(|e| {
                anyhow!("{}", redact_secret(&e.to_string(), self.api_key.as_deref()))
            })?;
            return Ok(LlmReply { text, usage });
        }

        use futures_util::StreamExt;
        let mut stream = response.bytes_stream();
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut state = AnthropicSseAccumulator::default();
        let mut stream_error: Option<String> = None;

        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| {
                let msg = redact_secret(&e.to_string(), self.api_key.as_deref());
                anyhow!("Anthropic LLM stream interrupted: {msg}")
            })?;
            raw_buf.extend_from_slice(&bytes);
            while let Some(nl) = raw_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = raw_buf.drain(..=nl).collect();
                if let Some(err_msg) = state.feed_line(&line_bytes, on_status_preview) {
                    stream_error = Some(err_msg);
                    break;
                }
            }
            if stream_error.is_some() {
                break;
            }
        }
        if stream_error.is_none() && !raw_buf.is_empty() {
            stream_error = state.feed_line(&raw_buf, on_status_preview);
        }
        if let Some(err_msg) = stream_error {
            let clean = truncate_and_redact(&err_msg, self.api_key.as_deref(), MAX_ERROR_BODY_CHARS);
            bail!("Anthropic stream error: {clean}");
        }
        state.into_reply()
    }

    async fn consume_gemini_stream_or_json<F>(
        &self,
        response: reqwest::Response,
        on_status_preview: &mut F,
    ) -> Result<LlmReply>
    where
        F: FnMut(String),
    {
        if !Self::is_sse_response(&response) {
            let parsed = self.read_json_body(response).await?;
            let usage = parse_gemini_usage(&parsed);
            let text = parse_gemini_response(&parsed).map_err(|e| {
                anyhow!("{}", redact_secret(&e.to_string(), self.api_key.as_deref()))
            })?;
            return Ok(LlmReply { text, usage });
        }

        use futures_util::StreamExt;
        let mut stream = response.bytes_stream();
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut state = GeminiSseAccumulator::default();
        let mut stream_error: Option<String> = None;

        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| {
                let msg = redact_secret(&e.to_string(), self.api_key.as_deref());
                anyhow!("Gemini LLM stream interrupted: {msg}")
            })?;
            raw_buf.extend_from_slice(&bytes);
            while let Some(nl) = raw_buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = raw_buf.drain(..=nl).collect();
                if let Some(err_msg) = state.feed_line(&line_bytes, on_status_preview) {
                    stream_error = Some(err_msg);
                    break;
                }
            }
            if stream_error.is_some() {
                break;
            }
        }
        if stream_error.is_none() && !raw_buf.is_empty() {
            stream_error = state.feed_line(&raw_buf, on_status_preview);
        }
        if let Some(err_msg) = stream_error {
            let clean = truncate_and_redact(&err_msg, self.api_key.as_deref(), MAX_ERROR_BODY_CHARS);
            bail!("Gemini stream error: {clean}");
        }
        state.into_reply()
    }

    async fn chat_vision_with_limit_and_usage(
        &self,
        system: &str,
        messages: &[LlmMessage],
        max_tokens: u32,
    ) -> Result<LlmReply> {
        self.chat_vision_with_options(system, messages, max_tokens, false)
            .await
    }

    /// Execute a non-streaming vision turn with optional native `desktop_turn` tool schema injection
    /// and automatic HTTP-400 fallback for gateways that reject `tools`/`function`.
    pub async fn chat_vision_desktop_turn_with_usage(
        &self,
        system: &str,
        messages: &[LlmMessage],
    ) -> Result<LlmReply> {
        let limit = if self.config.realtime_game_mode {
            GAME_MODE_MAX_TOKENS
        } else {
            DEFAULT_MAX_TOKENS
        };
        let attach_tools = self.should_attach_native_tools();
        self.chat_vision_with_options(system, messages, limit, attach_tools)
            .await
    }

    async fn chat_vision_with_options(
        &self,
        system: &str,
        messages: &[LlmMessage],
        max_tokens: u32,
        attach_tools: bool,
    ) -> Result<LlmReply> {
        ensure!(!messages.is_empty(), "LLM request requires at least one message");
        let (url, mut body) = match self.config.provider {
            LlmProviderKind::OpenAiCompatible => (
                openai_endpoint(&self.config.base_url),
                build_openai_request(&self.config, system, messages, max_tokens),
            ),
            LlmProviderKind::Anthropic => (
                anthropic_endpoint(&self.config.base_url),
                build_anthropic_request(&self.config, system, messages, max_tokens),
            ),
            LlmProviderKind::Gemini => (
                gemini_endpoint(&self.config.base_url, &self.config.model),
                build_gemini_request(&self.config, system, messages, max_tokens),
            ),
            LlmProviderKind::GeminiLive => {
                bail!("Gemini Live provider uses WebSocket streaming instead of HTTP chat_vision")
            }
            LlmProviderKind::Skydive => bail!("Skydive provider is not supported by LlmClient"),
        };
        if attach_tools {
            attach_native_desktop_tool(self.config.provider, &mut body);
        }

        let response = self
            .send_with_tool_fallback(&url, body, attach_tools)
            .await?;
        let parsed = self.read_json_body(response).await?;

        let (text, usage) = match self.config.provider {
            LlmProviderKind::OpenAiCompatible => {
                (parse_openai_response(&parsed), parse_openai_usage(&parsed))
            }
            LlmProviderKind::Anthropic => (
                parse_anthropic_response(&parsed),
                parse_anthropic_usage(&parsed),
            ),
            LlmProviderKind::Gemini => {
                (parse_gemini_response(&parsed), parse_gemini_usage(&parsed))
            }
            LlmProviderKind::GeminiLive => {
                bail!("Gemini Live provider uses WebSocket streaming instead of HTTP chat_vision")
            }
            LlmProviderKind::Skydive => bail!("Skydive provider is not supported by LlmClient"),
        };

        let text = text.map_err(|e| {
            anyhow!("{}", redact_secret(&e.to_string(), self.api_key.as_deref()))
        })?;
        Ok(LlmReply { text, usage })
    }

    /// Locate a single visible UI element on a screenshot using a focused visual grounding prompt.
    ///
    /// Coordinates returned as `Some((x, y))` are in the `sent_w x sent_h` screenshot coordinate
    /// space; callers multiply by `(scale_x, scale_y)` to map back to physical screen pixels.
    pub async fn locate_target(
        &self,
        image_jpeg_b64: &str,
        sent_w: u32,
        sent_h: u32,
        target: &str,
    ) -> Result<Option<(f64, f64)>> {
        Ok(self
            .locate_target_with_usage(image_jpeg_b64, sent_w, sent_h, target)
            .await?
            .0)
    }

    /// Variant of [`Self::locate_target`] that also returns token usage from the grounder model.
    pub async fn locate_target_with_usage(
        &self,
        image_jpeg_b64: &str,
        sent_w: u32,
        sent_h: u32,
        target: &str,
    ) -> Result<(Option<(f64, f64)>, Option<LlmUsage>)> {
        ensure!(
            !image_jpeg_b64.trim().is_empty(),
            "Grounder locate_target requires a non-empty JPEG screenshot"
        );
        ensure!(
            sent_w > 0 && sent_h > 0,
            "Grounder locate_target requires positive screenshot dimensions"
        );
        let target = target.trim();
        if target.is_empty() {
            return Ok((None, None));
        }

        const SYSTEM: &str = "You are a precise UI visual grounder. Locate the center pixel (x, y) \
            of the requested element in the attached screenshot. Output STRICT JSON ONLY: \
            {\"found\":true,\"x\":123,\"y\":456} or {\"found\":false}. No extra explanation.";
        let user = format!(
            "Screenshot resolution: {sent_w}x{sent_h} pixels (x in 0..{sent_w}, y in 0..{sent_h}).\n\
             Find the center of: {target}\n\
             Reply with JSON only: {{\"found\":true,\"x\":<number>,\"y\":<number>}} or {{\"found\":false}}."
        );
        let messages = [LlmMessage {
            role: "user".to_owned(),
            text: user,
            image_jpeg_b64: Some(image_jpeg_b64.to_owned()),
        }];

        let reply = self
            .chat_vision_with_limit_and_usage(SYSTEM, &messages, GROUNDER_MAX_TOKENS)
            .await?;
        let coords = parse_locate_response(&reply.text, sent_w, sent_h)?;
        Ok((coords, reply.usage))
    }

    /// Send a minimal multimodal vision probe (with a 64x64 JPEG compatible with strict VLM minimum
    /// image patch sizes) to verify endpoint connectivity, auth, AND image support. If vision fails
    /// while text succeeds, reports a clear message warning that the selected model cannot read screenshots.
    pub async fn test_connection(&self) -> Result<String> {
        if self.config.is_live_stream() {
            return crate::llm::live::test_live_connection(&self.config).await;
        }
        use base64::{Engine as _, prelude::BASE64_STANDARD};

        let start = Instant::now();
        let probe_rgb = vec![128u8; (VISION_PROBE_SIZE * VISION_PROBE_SIZE * 3) as usize];
        let mut jpeg_buf = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_buf, 75)
            .encode(
                &probe_rgb,
                VISION_PROBE_SIZE,
                VISION_PROBE_SIZE,
                ExtendedColorType::Rgb8,
            )
            .context("Failed to encode vision probe JPEG")?;
        let probe_b64 = BASE64_STANDARD.encode(&jpeg_buf);

        let vision_probe = [LlmMessage {
            role: "user".to_owned(),
            text: "Reply with OK.".to_owned(),
            image_jpeg_b64: Some(probe_b64),
        }];
        match self.chat_vision("Reply briefly.", &vision_probe).await {
            Ok(reply) => {
                let elapsed_ms = start.elapsed().as_millis();
                let single_line = reply.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview = truncate_and_redact(&single_line, self.api_key.as_deref(), 80);
                if preview.is_empty() {
                    Ok(format!("视觉接口已连通 ({elapsed_ms}ms)"))
                } else {
                    Ok(format!("视觉接口已连通 ({elapsed_ms}ms): {preview}"))
                }
            }
            Err(vision_err) => {
                let text_probe = [LlmMessage {
                    role: "user".to_owned(),
                    text: "Reply with OK.".to_owned(),
                    image_jpeg_b64: None,
                }];
                if self.chat_vision("Reply briefly.", &text_probe).await.is_ok() {
                    bail!(
                        "该模型仅支持纯文本，不支持截图视觉输入（视觉探测报错：{vision_err}）。请更换支持多模态视觉的模型（如 qwen-vl / doubao-vision / kimi-vision / claude / gemini / gpt-4o）。"
                    );
                }
                Err(vision_err)
            }
        }
    }

    async fn send_with_retry(&self, url: &str, body: &Value) -> Result<reqwest::Response> {
        for attempt in 0..=MAX_RETRY_ATTEMPTS {
            let mut req = self.http.post(url).header("Content-Type", "application/json");
            match self.config.provider {
                LlmProviderKind::OpenAiCompatible => {
                    if let Some(key) = &self.api_key {
                        req = req.bearer_auth(key);
                    }
                    if self.config.base_url.to_ascii_lowercase().contains("openrouter.ai") {
                        req = req
                            .header("HTTP-Referer", "https://landdive.local")
                            .header("X-Title", "Landdive");
                    }
                }
                LlmProviderKind::Anthropic => {
                    req = req
                        .header("anthropic-version", "2023-06-01")
                        .header("anthropic-beta", "prompt-caching-2024-07-31");
                    if let Some(key) = &self.api_key {
                        req = req.header("x-api-key", key);
                    }
                }
                LlmProviderKind::Gemini => {
                    // Always send Gemini API key in header rather than URL query to prevent URL leakage.
                    if let Some(key) = &self.api_key {
                        req = req.header("x-goog-api-key", key);
                    }
                }
                LlmProviderKind::GeminiLive => {
                    bail!("Gemini Live provider uses WebSocket streaming instead of HTTP post_json")
                }
                LlmProviderKind::Skydive => {
                    bail!("Skydive provider is not supported by LlmClient")
                }
            }

            match req.json(body).send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return Ok(response);
                    }
                    if is_retryable_status(status) && attempt < MAX_RETRY_ATTEMPTS {
                        let retry_after = parse_retry_after(response.headers());
                        let _ = response.bytes().await;
                        let delay =
                            compute_retry_delay(attempt, retry_after, self.retry_base_delay);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    let text = response.text().await.unwrap_or_default();
                    let snippet =
                        truncate_and_redact(&text, self.api_key.as_deref(), MAX_ERROR_BODY_CHARS);
                    if snippet.is_empty() {
                        bail!("LLM API error HTTP {status}");
                    }
                    bail!("LLM API error HTTP {status}: {snippet}");
                }
                Err(err) => {
                    if is_retryable_transport_error(&err) && attempt < MAX_RETRY_ATTEMPTS {
                        let delay = compute_retry_delay(attempt, None, self.retry_base_delay);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    let msg = redact_secret(&err.to_string(), self.api_key.as_deref());
                    bail!("LLM network request failed: {msg}");
                }
            }
        }
        bail!("LLM request exhausted retry budget")
    }

    #[allow(dead_code)]
    async fn post_json(&self, url: &str, body: &Value) -> Result<String> {
        let response = self.send_with_retry(url, body).await?;
        response.text().await.map_err(|e| {
            let msg = redact_secret(&e.to_string(), self.api_key.as_deref());
            anyhow!("Failed reading LLM response body: {msg}")
        })
    }
}

/// Canonical tool name for native structured desktop turns across OpenAI, Anthropic, and Gemini.
pub(crate) const DESKTOP_TURN_TOOL_NAME: &str = "desktop_turn";

/// JSON Schema for the `desktop_turn` tool, strictly isomorphic with [`crate::llm::prompt::parse_agent_turn`].
pub(crate) fn desktop_turn_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "thought": {
                "type": "string",
                "description": "Brief visual reasoning for the current screen state."
            },
            "status": {
                "type": "string",
                "description": "Short human-readable status bar text."
            },
            "reply": {
                "type": "string",
                "description": "Optional user-facing answer or explanation."
            },
            "done": {
                "type": "boolean",
                "description": "Set true only when the user's goal is completely finished."
            },
            "summary": {
                "type": "string",
                "description": "Short summary when done=true."
            },
            "actions": {
                "type": "array",
                "description": "Ordered list of desktop actions to execute in this turn.",
                "items": {
                    "type": "object",
                    "properties": {
                        "type": { "type": "string" }
                    },
                    "required": ["type"]
                }
            }
        },
        "required": ["thought", "status", "done", "summary", "actions"]
    })
}

/// Determine whether native `desktop_turn` tool calling should be attached by default for an endpoint.
/// Restricted to official OpenAI, Anthropic, and Gemini endpoints so third-party gateways, Ollama,
/// and local mock servers remain 100% untouched unless explicitly requested.
pub(crate) fn supports_native_desktop_tool(provider: LlmProviderKind, base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    match provider {
        LlmProviderKind::OpenAiCompatible => lower.contains("api.openai.com"),
        LlmProviderKind::Anthropic => lower.contains("api.anthropic.com"),
        LlmProviderKind::Gemini => lower.contains("generativelanguage.googleapis.com"),
        LlmProviderKind::GeminiLive | LlmProviderKind::Skydive => false,
    }
}

/// Attach protocol-native `desktop_turn` tool definitions to a request body.
pub(crate) fn attach_native_desktop_tool(provider: LlmProviderKind, body: &mut Value) {
    let schema = desktop_turn_tool_schema();
    match provider {
        LlmProviderKind::OpenAiCompatible => {
            body["tools"] = json!([{
                "type": "function",
                "function": {
                    "name": DESKTOP_TURN_TOOL_NAME,
                    "description": "Emit the structured desktop reasoning, status, actions, and completion flag for this turn.",
                    "parameters": schema,
                }
            }]);
            body["tool_choice"] = json!("auto");
        }
        LlmProviderKind::Anthropic => {
            body["tools"] = json!([{
                "name": DESKTOP_TURN_TOOL_NAME,
                "description": "Emit the structured desktop reasoning, status, actions, and completion flag for this turn.",
                "input_schema": schema,
            }]);
            body["tool_choice"] = json!({ "type": "auto" });
        }
        LlmProviderKind::Gemini => {
            body["tools"] = json!([{
                "functionDeclarations": [{
                    "name": DESKTOP_TURN_TOOL_NAME,
                    "description": "Emit the structured desktop reasoning, status, actions, and completion flag for this turn.",
                    "parameters": {
                        "type": "OBJECT",
                        "properties": {
                            "thought": { "type": "STRING" },
                            "status": { "type": "STRING" },
                            "reply": { "type": "STRING" },
                            "done": { "type": "BOOLEAN" },
                            "summary": { "type": "STRING" },
                            "actions": {
                                "type": "ARRAY",
                                "items": {
                                    "type": "OBJECT",
                                    "properties": {
                                        "type": { "type": "STRING" }
                                    }
                                }
                            }
                        },
                        "required": ["thought", "status", "done", "summary", "actions"]
                    }
                }]
            }]);
            body["toolConfig"] = json!({
                "functionCallingConfig": {
                    "mode": "AUTO"
                }
            });
        }
        LlmProviderKind::GeminiLive | LlmProviderKind::Skydive => {}
    }
}

/// Remove protocol-native tool fields from a request body prior to transparent HTTP 400 retry.
pub(crate) fn strip_native_desktop_tool(body: &mut Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.remove("tools");
        obj.remove("tool_choice");
        obj.remove("toolConfig");
    }
}

/// Detect an HTTP 400 response indicating the upstream model or gateway does not support `tools`/`function`.
pub(crate) fn is_unsupported_tool_http_400(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("http 400")
        && (lower.contains("tool") || lower.contains("function"))
}

/// Remove optional reasoning/speed tuning fields (`reasoning_effort`, `service_tier`, `thinking`,
/// `thinkingConfig`) from a request body prior to transparent HTTP 400 fallback retry.
/// Returns `true` if at least one field was removed.
pub(crate) fn strip_optional_tuning_fields(provider: LlmProviderKind, body: &mut Value) -> bool {
    let mut removed = false;
    match provider {
        LlmProviderKind::OpenAiCompatible => {
            if let Some(obj) = body.as_object_mut() {
                removed |= obj.remove("reasoning_effort").is_some();
                removed |= obj.remove("service_tier").is_some();
            }
        }
        LlmProviderKind::Anthropic => {
            if let Some(obj) = body.as_object_mut() {
                removed |= obj.remove("thinking").is_some();
            }
        }
        LlmProviderKind::Gemini => {
            if let Some(gen_cfg) = body
                .get_mut("generationConfig")
                .and_then(Value::as_object_mut)
            {
                removed |= gen_cfg.remove("thinkingConfig").is_some();
            }
        }
        LlmProviderKind::GeminiLive | LlmProviderKind::Skydive => {}
    }
    removed
}

/// Detect an HTTP 400 response indicating the upstream model or gateway rejected optional
/// reasoning/speed tuning fields (`reasoning_effort`, `service_tier`, `thinking`, `thinkingConfig`).
pub(crate) fn is_unsupported_tuning_http_400(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("http 400")
        && (lower.contains("reasoning_effort")
            || lower.contains("reasoning")
            || lower.contains("service_tier")
            || lower.contains("thinkingconfig")
            || lower.contains("thinking_config")
            || lower.contains("thinkingbudget")
            || lower.contains("thinking_budget")
            || lower.contains("budget_tokens")
            || lower.contains("thinking")
            || lower.contains("unknown parameter")
            || lower.contains("unsupported parameter")
            || lower.contains("unrecognized request argument")
            || lower.contains("extra inputs are not permitted")
            || lower.contains("unknown name"))
}

#[derive(Default)]
struct AnthropicSseAccumulator {
    current_event: String,
    text: String,
    tool_json: String,
    in_tool_use: bool,
    reported_status: bool,
    usage: LlmUsage,
    saw_usage: bool,
}

impl AnthropicSseAccumulator {
    fn feed_line<F>(&mut self, line_bytes: &[u8], on_status_preview: &mut F) -> Option<String>
    where
        F: FnMut(String),
    {
        let line = String::from_utf8_lossy(line_bytes);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            self.current_event.clear();
            return None;
        }
        if let Some(ev) = trimmed.strip_prefix("event:") {
            self.current_event = ev.trim().to_owned();
            return None;
        }
        let data = trimmed.strip_prefix("data:")?;
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return None;
        }
        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            return None;
        };
        let event_type = val["type"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(self.current_event.as_str());

        if event_type == "error" || val.get("error").is_some_and(|v| !v.is_null()) {
            let err = val.get("error").unwrap_or(&val);
            let msg = err["message"]
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| err.to_string());
            return Some(msg);
        }

        match event_type {
            "message_start" => {
                if let Some(u) = val
                    .get("message")
                    .and_then(parse_anthropic_usage)
                    .or_else(|| parse_anthropic_usage(&val))
                {
                    self.usage.prompt_tokens = self.usage.prompt_tokens.max(u.prompt_tokens);
                    self.usage.cached_tokens = self.usage.cached_tokens.max(u.cached_tokens);
                    self.usage.completion_tokens =
                        self.usage.completion_tokens.max(u.completion_tokens);
                    self.saw_usage = true;
                }
            }
            "content_block_start" => {
                let block = &val["content_block"];
                let is_tool = block["type"].as_str() == Some("tool_use");
                self.in_tool_use = is_tool;
                if is_tool
                    && let Some(input) = block.get("input").filter(|v| {
                        v.as_object().is_some_and(|m| !m.is_empty())
                    })
                    && let Ok(serialized) = serde_json::to_string(input)
                {
                    self.tool_json = serialized;
                    if !self.reported_status
                        && let Some(preview) =
                            extract_partial_json_string_field(&self.tool_json, "status")
                    {
                        self.reported_status = true;
                        on_status_preview(preview);
                    }
                } else if block["type"].as_str() == Some("text")
                    && let Some(initial) = block["text"].as_str()
                    && !initial.is_empty()
                {
                    self.text.push_str(initial);
                }
            }
            "content_block_delta" => {
                let delta = &val["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        if let Some(chunk) = delta["text"].as_str() {
                            self.text.push_str(chunk);
                            if !self.reported_status
                                && let Some(preview) =
                                    extract_partial_json_string_field(&self.text, "status")
                            {
                                self.reported_status = true;
                                on_status_preview(preview);
                            }
                        }
                    }
                    "input_json_delta" => {
                        if let Some(partial) = delta["partial_json"].as_str() {
                            self.in_tool_use = true;
                            self.tool_json.push_str(partial);
                            if !self.reported_status
                                && let Some(preview) =
                                    extract_partial_json_string_field(&self.tool_json, "status")
                            {
                                self.reported_status = true;
                                on_status_preview(preview);
                            }
                        }
                    }
                    "thinking_delta" | "signature_delta" => {}
                    _ => {
                        if let Some(partial) = delta["partial_json"].as_str() {
                            self.in_tool_use = true;
                            self.tool_json.push_str(partial);
                        } else if let Some(chunk) = delta["text"].as_str() {
                            self.text.push_str(chunk);
                        }
                    }
                }
            }
            "content_block_stop" => {
                self.in_tool_use = false;
            }
            "message_delta" => {
                if let Some(u) = val.get("usage").filter(|v| v.is_object()) {
                    if let Some(out) = u["output_tokens"].as_u64() {
                        self.usage.completion_tokens = self.usage.completion_tokens.max(out);
                        self.saw_usage = true;
                    }
                    if let Some(inp) = u["input_tokens"].as_u64() {
                        self.usage.prompt_tokens = self.usage.prompt_tokens.max(inp);
                        self.saw_usage = true;
                    }
                    if let Some(cached) = u["cache_read_input_tokens"].as_u64() {
                        self.usage.cached_tokens = self.usage.cached_tokens.max(cached);
                        self.saw_usage = true;
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn into_reply(self) -> Result<LlmReply> {
        let usage = (self.saw_usage && !self.usage.is_empty()).then_some(self.usage);
        if !self.tool_json.trim().is_empty() {
            return Ok(LlmReply {
                text: self.tool_json,
                usage,
            });
        }
        ensure!(
            !self.text.trim().is_empty(),
            "Empty streaming response from Anthropic provider"
        );
        Ok(LlmReply {
            text: self.text,
            usage,
        })
    }
}

#[derive(Default)]
struct GeminiSseAccumulator {
    text: String,
    tool_json: Option<String>,
    reported_status: bool,
    usage: Option<LlmUsage>,
}

impl GeminiSseAccumulator {
    fn feed_line<F>(&mut self, line_bytes: &[u8], on_status_preview: &mut F) -> Option<String>
    where
        F: FnMut(String),
    {
        let line = String::from_utf8_lossy(line_bytes);
        let data = line.trim().strip_prefix("data:")?;
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return None;
        }
        let Ok(val) = serde_json::from_str::<Value>(payload) else {
            return None;
        };
        if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
            let msg = err["message"]
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| err.to_string());
            return Some(msg);
        }
        if let Some(reason) = val["promptFeedback"]["blockReason"].as_str() {
            return Some(format!("Gemini blocked prompt: {reason}"));
        }
        if let Some(u) = parse_gemini_usage(&val) {
            self.usage = Some(u);
        }
        if let Some(parts) = val["candidates"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|c| c["content"]["parts"].as_array())
        {
            for part in parts {
                if part["thought"].as_bool() == Some(true) {
                    continue;
                }
                if let Some(args) = part
                    .get("functionCall")
                    .and_then(|fc| fc.get("args"))
                    .filter(|v| !v.is_null())
                    && let Ok(serialized) = serde_json::to_string(args)
                    && !serialized.trim().is_empty()
                {
                    if !self.reported_status
                        && let Some(preview) =
                            extract_partial_json_string_field(&serialized, "status")
                    {
                        self.reported_status = true;
                        on_status_preview(preview);
                    }
                    self.tool_json = Some(serialized);
                    continue;
                }
                if let Some(chunk) = part["text"].as_str() {
                    self.text.push_str(chunk);
                    if !self.reported_status
                        && let Some(preview) =
                            extract_partial_json_string_field(&self.text, "status")
                    {
                        self.reported_status = true;
                        on_status_preview(preview);
                    }
                }
            }
        }
        None
    }

    fn into_reply(self) -> Result<LlmReply> {
        if let Some(tool) = self.tool_json.filter(|s| !s.trim().is_empty()) {
            return Ok(LlmReply {
                text: tool,
                usage: self.usage,
            });
        }
        ensure!(
            !self.text.trim().is_empty(),
            "Empty streaming response from Gemini provider"
        );
        Ok(LlmReply {
            text: self.text,
            usage: self.usage,
        })
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 529)
}

fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_body() || err.is_request()
}

pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER));
    }
    if let Ok(secs_f) = raw.parse::<f64>()
        && secs_f.is_finite()
        && secs_f >= 0.0
    {
        return Some(Duration::from_secs_f64(secs_f.min(MAX_RETRY_AFTER.as_secs_f64())));
    }
    None
}

fn compute_retry_delay(
    attempt: usize,
    retry_after: Option<Duration>,
    base_delay: Duration,
) -> Duration {
    if let Some(d) = retry_after {
        return d.min(MAX_RETRY_AFTER);
    }
    let mult = 1u32.checked_shl(attempt.min(6) as u32).unwrap_or(64);
    base_delay.saturating_mul(mult).min(MAX_BACKOFF_DELAY)
}

fn supports_openai_stream_usage(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    lower.contains("api.openai.com")
        || lower.contains("openrouter.ai")
        || lower.contains("api.landdive.ai")
        || lower.contains("dashscope.aliyuncs.com")
        || lower.contains("ark.cn-beijing.volces.com")
        || lower.contains("api.moonshot.cn")
}

fn decode_hex_u16(chars: &mut std::str::Chars<'_>) -> Option<u16> {
    let mut val: u16 = 0;
    for _ in 0..4 {
        let ch = chars.next()?;
        let digit = ch.to_digit(16)? as u16;
        val = (val << 4) | digit;
    }
    Some(val)
}

fn extract_partial_json_string_field(raw: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let idx = raw.find(&needle)?;
    let after_key = raw[idx + needle.len()..].trim_start();
    let after_colon = after_key.strip_prefix(':')?.trim_start();
    let content = after_colon.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = content.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let esc = chars.next()?;
            match esc {
                'n' | 'r' | 't' => out.push(' '),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000C}'),
                'u' => {
                    let code = decode_hex_u16(&mut chars)?;
                    if (0xD800..=0xDBFF).contains(&code) {
                        // UTF-16 surrogate pair (`\uD83D\uDE00`).
                        if chars.next()? == '\\' && chars.next()? == 'u' {
                            let low = decode_hex_u16(&mut chars)?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let scalar = 0x10000
                                    + (((u32::from(code) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                if let Some(decoded) = char::from_u32(scalar) {
                                    out.push(decoded);
                                }
                            }
                        }
                    } else if let Some(decoded) = char::from_u32(u32::from(code)) {
                        out.push(decoded);
                    }
                }
                other => out.push(other),
            }
        } else if ch == '"' {
            let trimmed = out.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_owned());
        } else {
            out.push(ch);
        }
    }
    None
}

fn truncate_and_redact(raw: &str, secret: Option<&str>, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = redact_secret(&collapsed, secret);
    if clean.chars().count() > max_chars {
        let prefix: String = clean.chars().take(max_chars).collect();
        format!("{prefix}...")
    } else {
        clean
    }
}

pub(crate) fn openai_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

pub(crate) fn anthropic_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

pub(crate) fn gemini_endpoint(base_url: &str, model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.contains(":generateContent") {
        return trimmed.to_owned();
    }
    let clean_model = model.trim().trim_start_matches("models/");
    if trimmed.ends_with("/v1beta") || trimmed.ends_with("/v1") {
        format!("{trimmed}/models/{clean_model}:generateContent")
    } else {
        format!("{trimmed}/v1beta/models/{clean_model}:generateContent")
    }
}

pub(crate) fn gemini_stream_endpoint(base_url: &str, model: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.contains(":streamGenerateContent") {
        return if trimmed.contains("alt=sse") {
            trimmed.to_owned()
        } else if trimmed.contains('?') {
            format!("{trimmed}&alt=sse")
        } else {
            format!("{trimmed}?alt=sse")
        };
    }
    if trimmed.contains(":generateContent") {
        let swapped = trimmed.replacen(":generateContent", ":streamGenerateContent", 1);
        return if swapped.contains("alt=sse") {
            swapped
        } else if swapped.contains('?') {
            format!("{swapped}&alt=sse")
        } else {
            format!("{swapped}?alt=sse")
        };
    }
    let clean_model = model.trim().trim_start_matches("models/");
    if trimmed.ends_with("/v1beta") || trimmed.ends_with("/v1") {
        format!("{trimmed}/models/{clean_model}:streamGenerateContent?alt=sse")
    } else {
        format!("{trimmed}/v1beta/models/{clean_model}:streamGenerateContent?alt=sse")
    }
}

pub(crate) fn is_openai_reasoning_model(model: &str) -> bool {
    let raw = model.trim().to_ascii_lowercase();
    let base = raw.rsplit('/').next().unwrap_or(&raw);
    base == "o1"
        || base.starts_with("o1-")
        || base == "o3"
        || base.starts_with("o3-")
        || base == "o4"
        || base.starts_with("o4-")
        || base == "gpt-5"
        || base.starts_with("gpt-5-")
        || base.starts_with("gpt-5.")
}

pub(crate) fn build_openai_request(
    config: &LlmConfig,
    system: &str,
    messages: &[LlmMessage],
    max_tokens: u32,
) -> Value {
    let mut out_messages = Vec::with_capacity(messages.len() + 1);
    if !system.trim().is_empty() {
        out_messages.push(json!({
            "role": "system",
            "content": system,
        }));
    }
    for msg in messages {
        let role = normalize_openai_role(&msg.role);
        if let Some(b64) = msg.image_jpeg_b64.as_deref().filter(|s| !s.is_empty()) {
            let mut parts = Vec::with_capacity(2);
            if !msg.text.is_empty() {
                parts.push(json!({
                    "type": "text",
                    "text": msg.text,
                }));
            }
            let detail = if config.realtime_game_mode && config.max_image_width <= 1024 {
                "auto"
            } else {
                "high"
            };
            parts.push(json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:image/jpeg;base64,{b64}"),
                    "detail": detail,
                }
            }));
            out_messages.push(json!({
                "role": role,
                "content": parts,
            }));
        } else {
            out_messages.push(json!({
                "role": role,
                "content": msg.text,
            }));
        }
    }
    let model = config.model.trim();
    let mut body = if is_openai_reasoning_model(model) {
        json!({
            "model": model,
            "max_completion_tokens": max_tokens,
            "messages": out_messages,
        })
    } else {
        json!({
            "model": model,
            "temperature": config.temperature,
            "max_tokens": max_tokens,
            "messages": out_messages,
        })
    };
    // Only send `reasoning_effort` when explicitly configured by the user (never implicitly in game mode).
    if let Some(effort) = config.effective_reasoning_effort() {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(tier) = config.request_service_tier() {
        body["service_tier"] = json!(tier);
    }
    body
}

fn normalize_openai_role(role: &str) -> &'static str {
    match role.trim().to_ascii_lowercase().as_str() {
        "system" => "system",
        "assistant" | "model" => "assistant",
        _ => "user",
    }
}

/// Map an explicit reasoning effort to Anthropic extended-thinking `budget_tokens`.
/// Empty strings and `"none"` leave extended thinking disabled (`None`).
pub(crate) fn anthropic_thinking_budget(effort: Option<&str>) -> Option<u32> {
    match effort.map(str::trim)? {
        "xlow" => Some(1024),
        "low" => Some(2048),
        "medium" => Some(4096),
        "high" => Some(8192),
        "xhigh" => Some(12288),
        _ => None,
    }
}

pub(crate) fn build_anthropic_request(
    config: &LlmConfig,
    system: &str,
    messages: &[LlmMessage],
    max_tokens: u32,
) -> Value {
    let mut out_messages: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let role = match msg.role.trim().to_ascii_lowercase().as_str() {
            "assistant" | "model" => "assistant",
            _ => "user",
        };
        // Anthropic Messages API requires the first message to have role "user".
        if out_messages.is_empty() && role != "user" {
            continue;
        }
        let mut content = Vec::new();
        if let Some(b64) = msg.image_jpeg_b64.as_deref().filter(|s| !s.is_empty()) {
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": b64,
                }
            }));
        }
        if !msg.text.is_empty() || content.is_empty() {
            content.push(json!({
                "type": "text",
                "text": msg.text,
            }));
        }
        // Merge consecutive messages with the same role as required by Anthropic Messages API.
        if let Some(prev) = out_messages.last_mut()
            && prev["role"].as_str() == Some(role)
            && let Some(arr) = prev["content"].as_array_mut()
        {
            arr.extend(content);
            continue;
        }
        out_messages.push(json!({
            "role": role,
            "content": content,
        }));
    }

    let thinking_budget = anthropic_thinking_budget(config.effective_reasoning_effort());
    let effective_max_tokens = match thinking_budget {
        Some(budget) => max_tokens.max(budget.saturating_add(1024)),
        None => max_tokens,
    };
    let mut body = json!({
        "model": config.model.trim(),
        "max_tokens": effective_max_tokens,
        "messages": out_messages,
    });
    if let Some(budget) = thinking_budget {
        // Anthropic extended thinking rejects non-1.0 temperature values, so omit `temperature`.
        body["thinking"] = json!({
            "type": "enabled",
            "budget_tokens": budget,
        });
    } else {
        body["temperature"] = json!(config.temperature);
    }
    if !system.trim().is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": system,
            "cache_control": { "type": "ephemeral" }
        }]);
    }
    body
}

/// Compute Gemini `thinkingConfig.thinkingBudget` from model family, explicit reasoning effort,
/// and `realtime_game_mode`. Guards `-pro` models from receiving `thinkingBudget: 0` (HTTP 400).
pub(crate) fn gemini_thinking_budget(
    model: &str,
    effort: Option<&str>,
    realtime_game_mode: bool,
) -> Option<u32> {
    let m = model.trim().to_ascii_lowercase();
    let is_pro = m.contains("pro");
    if let Some(effort) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        let is_thinking_family = m.contains("gemini-2.5") || m.contains("gemini-3");
        if !is_thinking_family {
            return None;
        }
        return match effort {
            "none" => Some(if is_pro { 128 } else { 0 }),
            "xlow" => Some(512),
            "low" => Some(1024),
            "medium" => Some(4096),
            "high" => Some(8192),
            "xhigh" => Some(16384),
            _ => None,
        };
    }
    // In real-time game mode without an explicit effort, disable hidden thinking tokens ONLY on
    // non-Pro Gemini 2.5 Flash variants (gemini-2.5-pro rejects thinkingBudget: 0 with HTTP 400).
    if realtime_game_mode && m.contains("2.5") && m.contains("flash") && !is_pro {
        return Some(0);
    }
    None
}

pub(crate) fn build_gemini_request(
    config: &LlmConfig,
    system: &str,
    messages: &[LlmMessage],
    max_tokens: u32,
) -> Value {
    let mut contents: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        let role = match msg.role.trim().to_ascii_lowercase().as_str() {
            "assistant" | "model" => "model",
            _ => "user",
        };
        // Gemini generateContent requires contents[0] to start with a "user" turn.
        if contents.is_empty() && role != "user" {
            continue;
        }
        let mut parts = Vec::new();
        if !msg.text.is_empty() {
            parts.push(json!({ "text": msg.text }));
        }
        if let Some(b64) = msg.image_jpeg_b64.as_deref().filter(|s| !s.is_empty()) {
            parts.push(json!({
                "inlineData": {
                    "mimeType": "image/jpeg",
                    "data": b64,
                }
            }));
        }
        if parts.is_empty() {
            parts.push(json!({ "text": "" }));
        }
        // Merge consecutive same-role turns so Gemini never rejects adjacent user/user or model/model entries.
        if let Some(prev) = contents.last_mut()
            && prev["role"].as_str() == Some(role)
            && let Some(arr) = prev["parts"].as_array_mut()
        {
            arr.extend(parts);
            continue;
        }
        contents.push(json!({
            "role": role,
            "parts": parts,
        }));
    }

    let mut gen_cfg = json!({
        "temperature": config.temperature,
        "maxOutputTokens": max_tokens,
    });
    if let Some(budget) = gemini_thinking_budget(
        &config.model,
        config.effective_reasoning_effort(),
        config.realtime_game_mode,
    ) {
        gen_cfg["thinkingConfig"] = json!({ "thinkingBudget": budget });
    }
    let mut body = json!({
        "contents": contents,
        "generationConfig": gen_cfg
    });
    if !system.trim().is_empty() {
        body["systemInstruction"] = json!({
            "parts": [{ "text": system }]
        });
    }
    body
}

pub(crate) fn parse_openai_response(body: &Value) -> Result<String> {
    if let Some(err) = body.get("error") {
        let msg = err["message"]
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        bail!("OpenAI-compatible error: {msg}");
    }
    let choice = body["choices"]
        .as_array()
        .and_then(|arr| arr.first())
        .context("Missing choices[0] in OpenAI-compatible response")?;
    let message = &choice["message"];
    if let Some(args_val) = message["tool_calls"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|tc| tc.get("function"))
        .and_then(|f| f.get("arguments"))
    {
        if let Some(args_str) = args_val.as_str() {
            if !args_str.trim().is_empty() {
                return Ok(args_str.to_owned());
            }
        } else if args_val.is_object()
            && let Ok(serialized) = serde_json::to_string(args_val)
            && !serialized.trim().is_empty()
        {
            return Ok(serialized);
        }
    }
    if let Some(text) = message["content"].as_str() {
        if !text.trim().is_empty() {
            return Ok(text.to_owned());
        }
    } else if let Some(parts) = message["content"].as_array() {
        let joined: String = parts
            .iter()
            .filter_map(|p| {
                if p["type"].as_str().is_none_or(|t| t == "text" || t == "output_text") {
                    p["text"].as_str()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.trim().is_empty() {
            return Ok(joined);
        }
    }
    if let Some(reasoning) = message["reasoning_content"].as_str()
        && !reasoning.trim().is_empty()
    {
        return Ok(reasoning.to_owned());
    }
    bail!("Empty content in OpenAI-compatible response")
}

pub(crate) fn parse_anthropic_response(body: &Value) -> Result<String> {
    if let Some(err) = body.get("error") {
        let msg = err["message"]
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        bail!("Anthropic error: {msg}");
    }
    let blocks = body["content"]
        .as_array()
        .context("Missing content array in Anthropic response")?;
    for block in blocks {
        if block["type"].as_str() == Some("tool_use")
            && let Some(input) = block.get("input").filter(|v| !v.is_null())
            && let Ok(serialized) = serde_json::to_string(input)
            && !serialized.trim().is_empty()
        {
            return Ok(serialized);
        }
    }
    let joined: String = blocks
        .iter()
        .filter_map(|block| {
            if block["type"].as_str() == Some("text") {
                block["text"].as_str()
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(!joined.trim().is_empty(), "Empty text in Anthropic response");
    Ok(joined)
}

pub(crate) fn parse_gemini_response(body: &Value) -> Result<String> {
    if let Some(err) = body.get("error") {
        let msg = err["message"]
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| err.to_string());
        bail!("Gemini error: {msg}");
    }
    if let Some(reason) = body["promptFeedback"]["blockReason"].as_str() {
        bail!("Gemini blocked prompt: {reason}");
    }
    let parts = body["candidates"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|c| c["content"]["parts"].as_array())
        .context("Missing candidates[0].content.parts in Gemini response")?;
    for part in parts {
        if part["thought"].as_bool() == Some(true) {
            continue;
        }
        if let Some(args) = part
            .get("functionCall")
            .and_then(|fc| fc.get("args"))
            .filter(|v| !v.is_null())
            && let Ok(serialized) = serde_json::to_string(args)
            && !serialized.trim().is_empty()
        {
            return Ok(serialized);
        }
    }
    let joined: String = parts
        .iter()
        // Skip internal reasoning/thought chunks emitted by Gemini 2.5 thinking models.
        .filter(|part| part["thought"].as_bool() != Some(true))
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(!joined.trim().is_empty(), "Empty text in Gemini response");
    Ok(joined)
}

pub(crate) fn parse_openai_usage(body: &Value) -> Option<LlmUsage> {
    let u = body.get("usage").filter(|v| v.is_object())?;
    let prompt_tokens = u["prompt_tokens"]
        .as_u64()
        .or_else(|| u["input_tokens"].as_u64())
        .unwrap_or(0);
    let completion_tokens = u["completion_tokens"]
        .as_u64()
        .or_else(|| u["output_tokens"].as_u64())
        .unwrap_or(0);
    let cached_tokens = u["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
        .unwrap_or(0);
    let usage = LlmUsage {
        prompt_tokens,
        completion_tokens,
        cached_tokens,
    };
    (!usage.is_empty()).then_some(usage)
}

pub(crate) fn parse_anthropic_usage(body: &Value) -> Option<LlmUsage> {
    let u = body.get("usage").filter(|v| v.is_object())?;
    let base_in = u["input_tokens"].as_u64().unwrap_or(0);
    let cache_create = u["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    let cache_read = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
    let prompt_tokens = base_in
        .saturating_add(cache_create)
        .saturating_add(cache_read);
    let completion_tokens = u["output_tokens"].as_u64().unwrap_or(0);
    let usage = LlmUsage {
        prompt_tokens,
        completion_tokens,
        cached_tokens: cache_read,
    };
    (!usage.is_empty()).then_some(usage)
}

pub(crate) fn parse_gemini_usage(body: &Value) -> Option<LlmUsage> {
    let u = body.get("usageMetadata").filter(|v| v.is_object())?;
    let prompt_tokens = u["promptTokenCount"].as_u64().unwrap_or(0);
    let cand = u["candidatesTokenCount"].as_u64().unwrap_or(0);
    let thoughts = u["thoughtsTokenCount"].as_u64().unwrap_or(0);
    let completion_tokens = cand.saturating_add(thoughts);
    let cached_tokens = u["cachedContentTokenCount"].as_u64().unwrap_or(0);
    let usage = LlmUsage {
        prompt_tokens,
        completion_tokens,
        cached_tokens,
    };
    (!usage.is_empty()).then_some(usage)
}

/// Fault-tolerant parser for Grounder `locate_target` responses.
/// Strips `<think>...</think>` blocks and markdown code fences, then extracts `(x, y)` in
/// `sent_w x sent_h` screenshot coordinates. Supports direct pixel coordinates, `[0, 1]`
/// fractional coordinates, and `[0, 1000]` normalized coordinates (including Gemini `box_2d`).
pub(crate) fn parse_locate_response(
    raw: &str,
    sent_w: u32,
    sent_h: u32,
) -> Result<Option<(f64, f64)>> {
    let (_, stripped) = strip_think_tags(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Some(val) = extract_first_json_value(trimmed) else {
        return Ok(None);
    };
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };

    if obj.get("found").and_then(Value::as_bool) == Some(false) {
        return Ok(None);
    }

    let Some((mut x, mut y, explicit_1000)) = extract_locate_xy(&val) else {
        return Ok(None);
    };

    // 1. Normalized [0, 1] fractional coordinates (e.g. 0.45, 0.30).
    let looks_unit_normalized = !explicit_1000
        && sent_w > 1
        && sent_h > 1
        && (0.0..=1.0).contains(&x)
        && (0.0..=1.0).contains(&y)
        && ((x > 0.0 && x < 1.0) || (y > 0.0 && y < 1.0));
    if looks_unit_normalized {
        x *= f64::from(sent_w);
        y *= f64::from(sent_h);
    } else {
        // 2. Normalized [0, 1000] coordinates (common in UI-TARS, Qwen-VL, Doubao, Gemini box_2d).
        let explicit_flag = explicit_1000 || has_normalized_1000_marker(obj);
        let exceeds_sent_within_1000 = (0.0..=1000.0).contains(&x)
            && (0.0..=1000.0).contains(&y)
            && ((sent_h < 1000 && y > f64::from(sent_h))
                || (sent_w < 1000 && x > f64::from(sent_w)));
        if (explicit_flag && (0.0..=1000.0).contains(&x) && (0.0..=1000.0).contains(&y))
            || exceeds_sent_within_1000
        {
            x = (x / 1000.0) * f64::from(sent_w);
            y = (y / 1000.0) * f64::from(sent_h);
        }
    }

    let max_x = f64::from(sent_w.saturating_sub(1));
    let max_y = f64::from(sent_h.saturating_sub(1));
    Ok(Some((x.clamp(0.0, max_x), y.clamp(0.0, max_y))))
}

fn has_normalized_1000_marker(obj: &serde_json::Map<String, Value>) -> bool {
    if obj.get("normalized_1000").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    for key in ["scale", "coord_scale", "norm_scale"] {
        if obj.get(key).and_then(locate_f64).is_some_and(|v| (v - 1000.0).abs() < 1e-6) {
            return true;
        }
    }
    for key in ["coord_system", "coordinate_space", "coords_type", "space"] {
        if obj
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("1000"))
        {
            return true;
        }
    }
    false
}

fn locate_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|n| n.is_finite())
}

fn extract_locate_xy(val: &Value) -> Option<(f64, f64, bool)> {
    if let (Some(x), Some(y)) = (locate_f64(&val["norm_x"]), locate_f64(&val["norm_y"])) {
        return Some((x, y, true));
    }
    if let (Some(x), Some(y)) = (
        locate_f64(&val["x"]).or_else(|| locate_f64(&val["cx"])),
        locate_f64(&val["y"]).or_else(|| locate_f64(&val["cy"])),
    ) {
        return Some((x, y, false));
    }
    for key in ["point", "center", "coords", "coordinate", "position"] {
        if let Some(arr) = val[key].as_array()
            && arr.len() >= 2
            && let (Some(x), Some(y)) = (locate_f64(&arr[0]), locate_f64(&arr[1]))
        {
            return Some((x, y, false));
        }
        if val[key].is_object()
            && let (Some(x), Some(y)) = (locate_f64(&val[key]["x"]), locate_f64(&val[key]["y"]))
        {
            return Some((x, y, false));
        }
    }
    // Gemini native 0..1000 `[ymin, xmin, ymax, xmax]` convention.
    if let Some(arr) = val["box_2d"].as_array()
        && arr.len() == 4
        && let (Some(y1), Some(x1), Some(y2), Some(x2)) = (
            locate_f64(&arr[0]),
            locate_f64(&arr[1]),
            locate_f64(&arr[2]),
            locate_f64(&arr[3]),
        )
    {
        return Some(((x1 + x2) / 2.0, (y1 + y2) / 2.0, true));
    }
    for key in ["bbox", "box", "bbox_2d"] {
        if let Some(arr) = val[key].as_array()
            && arr.len() == 4
            && let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                locate_f64(&arr[0]),
                locate_f64(&arr[1]),
                locate_f64(&arr[2]),
                locate_f64(&arr[3]),
            )
        {
            return Some(((x1 + x2) / 2.0, (y1 + y2) / 2.0, false));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State, http::StatusCode, routing::post};
    use image::{Rgb, RgbImage};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    fn sample_jpeg(width: u32, height: u32) -> Vec<u8> {
        let mut img = RgbImage::new(width, height);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 255) as u8, (y % 255) as u8, 128]);
        }
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 80)
            .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    #[test]
    fn prepare_jpeg_scales_down_wide_screenshots_and_computes_coordinate_ratios() {
        let wide = sample_jpeg(2560, 1440);
        let prepared = prepare_jpeg_for_llm(&wide, 2560, 1440, 1280).unwrap();
        assert_eq!(prepared.sent_width, 1280);
        assert_eq!(prepared.sent_height, 720);
        assert!((prepared.scale_x - 2.0).abs() < 1e-6);
        assert!((prepared.scale_y - 2.0).abs() < 1e-6);
        let decoded = image::load_from_memory(&prepared.jpeg).unwrap();
        assert_eq!(decoded.dimensions(), (1280, 720));

        // Small image passes through without re-encoding
        let small = sample_jpeg(800, 600);
        let pass = prepare_jpeg_for_llm(&small, 1600, 1200, 1280).unwrap();
        assert_eq!(pass.jpeg, small);
        assert_eq!(pass.sent_width, 800);
        assert!((pass.scale_x - 2.0).abs() < 1e-6);
    }

    #[test]
    fn endpoint_builders_avoid_duplicate_paths() {
        assert_eq!(
            openai_endpoint("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            openai_endpoint("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            anthropic_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_endpoint("http://127.0.0.1:8080/v1"),
            "http://127.0.0.1:8080/v1/messages"
        );
        assert_eq!(
            gemini_endpoint("https://generativelanguage.googleapis.com", "gemini-2.5-flash"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            gemini_endpoint("http://127.0.0.1:8080/v1", "models/gemini-2.5-flash"),
            "http://127.0.0.1:8080/v1/models/gemini-2.5-flash:generateContent"
        );
    }

    #[test]
    fn request_builders_and_response_parsers_work_for_all_three_protocols() {
        let msgs = [LlmMessage {
            role: "user".to_owned(),
            text: "Click OK".to_owned(),
            image_jpeg_b64: Some("AAAA".to_owned()),
        }];

        // OpenAI
        let mut cfg = LlmConfig::default();
        let oai = build_openai_request(&cfg, "sys", &msgs, 512);
        assert_eq!(oai["messages"][0]["role"], "system");
        assert_eq!(
            oai["messages"][1]["content"][1]["image_url"]["url"],
            "data:image/jpeg;base64,AAAA"
        );
        let oai_resp = json!({"choices": [{"message": {"content": "{\"done\":true}"}}]});
        assert_eq!(parse_openai_response(&oai_resp).unwrap(), "{\"done\":true}");

        // Anthropic (Prompt Caching system block)
        cfg.apply_preset("anthropic");
        let ant = build_anthropic_request(&cfg, "sys", &msgs, 512);
        assert_eq!(ant["system"][0]["type"], "text");
        assert_eq!(ant["system"][0]["text"], "sys");
        assert_eq!(ant["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(ant["messages"][0]["content"][0]["type"], "image");
        assert_eq!(ant["messages"][0]["content"][0]["source"]["data"], "AAAA");
        let ant_resp = json!({"content": [{"type": "text", "text": "hello claude"}]});
        assert_eq!(parse_anthropic_response(&ant_resp).unwrap(), "hello claude");

        // Gemini
        cfg.apply_preset("gemini");
        let gem = build_gemini_request(&cfg, "sys", &msgs, 512);
        assert_eq!(gem["systemInstruction"]["parts"][0]["text"], "sys");
        assert_eq!(gem["contents"][0]["parts"][1]["inlineData"]["data"], "AAAA");
        let gem_resp = json!({"candidates": [{"content": {"parts": [{"text": "hello gemini"}]}}]});
        assert_eq!(parse_gemini_response(&gem_resp).unwrap(), "hello gemini");
    }

    #[tokio::test]
    async fn mock_http_tests_all_protocols_and_redacts_401_secrets() {
        #[derive(Default)]
        struct CaptureState {
            last_path: Option<String>,
            last_body: Option<Value>,
        }
        let state = Arc::new(Mutex::new(CaptureState::default()));

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post({
                    let state = state.clone();
                    move |State(st): State<Arc<Mutex<CaptureState>>>, body: axum::Json<Value>| async move {
                        let _ = &state;
                        let mut g = st.lock().await;
                        g.last_path = Some("/v1/chat/completions".into());
                        g.last_body = Some(body.0);
                        axum::Json(json!({"choices": [{"message": {"content": "oai-ok"}}]}))
                    }
                }),
            )
            .route(
                "/v1/messages",
                post(|State(st): State<Arc<Mutex<CaptureState>>>, body: axum::Json<Value>| async move {
                    let mut g = st.lock().await;
                    g.last_path = Some("/v1/messages".into());
                    g.last_body = Some(body.0);
                    axum::Json(json!({"content": [{"type": "text", "text": "ant-ok"}]}))
                }),
            )
            .route(
                "/v1beta/models/gemini-test:generateContent",
                post(|State(st): State<Arc<Mutex<CaptureState>>>, body: axum::Json<Value>| async move {
                    let mut g = st.lock().await;
                    g.last_path = Some("/v1beta/models/gemini-test:generateContent".into());
                    g.last_body = Some(body.0);
                    axum::Json(json!({"candidates": [{"content": {"parts": [{"text": "gem-ok"}]}}]}))
                }),
            )
            .route(
                "/err/chat/completions",
                post(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        "unauthorized for key test-secret and Bearer tok_abc123",
                    )
                }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let msg = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: Some("AQID".into()),
        }];

        // OpenAI
        let mut cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/v1"),
            model: "test-model".into(),
            api_key: "test-secret".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(cfg.clone()).unwrap();
        assert_eq!(client.chat_vision("sys", &msg).await.unwrap(), "oai-ok");
        assert!(client.test_connection().await.unwrap().contains("oai-ok"));

        // Anthropic
        cfg.provider = LlmProviderKind::Anthropic;
        cfg.base_url = format!("http://{addr}");
        let ant_client = LlmClient::new(cfg.clone()).unwrap();
        assert_eq!(ant_client.chat_vision("sys", &msg).await.unwrap(), "ant-ok");

        // Gemini
        cfg.provider = LlmProviderKind::Gemini;
        cfg.base_url = format!("http://{addr}");
        cfg.model = "gemini-test".into();
        let gem_client = LlmClient::new(cfg.clone()).unwrap();
        assert_eq!(gem_client.chat_vision("sys", &msg).await.unwrap(), "gem-ok");

        // 401 error redaction
        cfg.provider = LlmProviderKind::OpenAiCompatible;
        cfg.base_url = format!("http://{addr}/err");
        let err_client = LlmClient::new(cfg).unwrap();
        let err = err_client.chat_vision("sys", &msg).await.unwrap_err().to_string();
        assert!(err.contains("401"), "{err}");
        assert!(!err.contains("test-secret"), "leaked secret: {err}");
        assert!(!err.contains("tok_abc123"), "leaked bearer: {err}");
        assert!(err.contains("[REDACTED]"), "{err}");

        server.abort();
    }

    #[test]
    fn parse_locate_response_handles_think_fences_bbox_normalized_and_not_found() {
        assert_eq!(
            parse_locate_response(r#"{"found":true,"x":310,"y":360}"#, 1280, 720).unwrap(),
            Some((310.0, 360.0))
        );
        assert_eq!(
            parse_locate_response(
                "<think>Button is near left center.</think>\n```json\n{\"found\": true, \"x\": \"420.5\", \"y\": 180}\n```",
                1280,
                720
            )
            .unwrap(),
            Some((420.5, 180.0))
        );
        assert_eq!(
            parse_locate_response(r#"{"found":true,"bbox":[100,200,300,400]}"#, 1280, 720)
                .unwrap(),
            Some((200.0, 300.0))
        );
        // Normalized [0, 1] fractional output scales into sent screenshot space.
        assert_eq!(
            parse_locate_response(r#"{"found":true,"x":0.5,"y":0.25}"#, 1000, 800).unwrap(),
            Some((500.0, 200.0))
        );
        // Out-of-bounds coordinates clamp cleanly to sent image dimensions.
        assert_eq!(
            parse_locate_response(r#"{"found":true,"x":9999,"y":-50}"#, 1280, 720).unwrap(),
            Some((1279.0, 0.0))
        );
        assert_eq!(
            parse_locate_response(r#"{"found":false}"#, 1280, 720).unwrap(),
            None
        );
        assert_eq!(
            parse_locate_response("Cannot find target on screen", 1280, 720).unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn locate_target_round_trips_over_mock_http_endpoint() {
        let saw_target = Arc::new(Mutex::new(String::new()));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(st): State<Arc<Mutex<String>>>, body: axum::Json<Value>| async move {
                        let serialized = body.0.to_string();
                        *st.lock().await = serialized.clone();
                        let reply = if serialized.contains("missing icon") {
                            r#"{"found":false}"#
                        } else {
                            "<think>Locate confirm button</think>\n```json\n{\"found\":true,\"x\":310,\"y\":360}\n```"
                        };
                        axum::Json(json!({
                            "choices": [{"message": {"content": reply}}]
                        }))
                    },
                ),
            )
            .with_state(saw_target.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/v1"),
            model: "qwen2.5vl:7b".into(),
            api_key: String::new(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(cfg).unwrap();

        let found = client
            .locate_target("AQID", 1280, 720, "绿色确认按钮")
            .await
            .unwrap();
        assert_eq!(found, Some((310.0, 360.0)));
        {
            let recorded = saw_target.lock().await;
            assert!(recorded.contains("绿色确认按钮"));
            assert!(recorded.contains("data:image/jpeg;base64,AQID"));
            assert!(recorded.contains("1280x720"));
        }

        let missed = client
            .locate_target("AQID", 1280, 720, "missing icon")
            .await
            .unwrap();
        assert_eq!(missed, None);

        server.abort();
    }

    #[test]
    fn openai_reasoning_models_use_max_completion_tokens_and_omit_temperature() {
        let msgs = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];
        for model in ["o1", "o3", "o3-mini", "o4-mini", "gpt-5", "gpt-5-mini", "openai/o3"] {
            let cfg = LlmConfig {
                model: model.into(),
                ..LlmConfig::default()
            };
            let body = build_openai_request(&cfg, "sys", &msgs, 1024);
            assert_eq!(body["max_completion_tokens"], 1024, "model={model}");
            assert!(body.get("max_tokens").is_none(), "model={model}");
            assert!(body.get("temperature").is_none(), "model={model}");
        }
        let standard = LlmConfig {
            model: "gpt-4o".into(),
            ..LlmConfig::default()
        };
        let body = build_openai_request(&standard, "sys", &msgs, 1024);
        assert_eq!(body["max_tokens"], 1024);
        assert!(body.get("temperature").is_some());
    }

    #[test]
    fn gemini_request_normalizes_leading_role_merges_turns_and_guards_pro_thinking_budget() {
        let msgs = [
            LlmMessage {
                role: "assistant".into(),
                text: "orphan leading model".into(),
                image_jpeg_b64: None,
            },
            LlmMessage {
                role: "user".into(),
                text: "u1".into(),
                image_jpeg_b64: None,
            },
            LlmMessage {
                role: "user".into(),
                text: "u2".into(),
                image_jpeg_b64: None,
            },
            LlmMessage {
                role: "assistant".into(),
                text: "m1".into(),
                image_jpeg_b64: None,
            },
            LlmMessage {
                role: "model".into(),
                text: "m2".into(),
                image_jpeg_b64: None,
            },
        ];

        // gemini-2.5-pro must NOT receive thinkingBudget: 0 even in realtime_game_mode.
        let mut pro_cfg = LlmConfig::default();
        pro_cfg.apply_preset("gemini");
        pro_cfg.model = "gemini-2.5-pro".into();
        pro_cfg.realtime_game_mode = true;
        let pro_body = build_gemini_request(&pro_cfg, "sys", &msgs, 1024);
        let contents = pro_body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 2);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[0]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(contents[1]["parts"].as_array().unwrap().len(), 2);
        assert!(pro_body["generationConfig"].get("thinkingConfig").is_none());

        // gemini-2.5-flash in realtime_game_mode DOES disable thinkingBudget.
        let mut flash_cfg = pro_cfg;
        flash_cfg.model = "gemini-2.5-flash".into();
        let flash_body = build_gemini_request(&flash_cfg, "sys", &msgs, 1024);
        assert_eq!(
            flash_body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            0
        );

        // parse_gemini_response skips thought blocks.
        let resp = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "internal chain of thought" },
                        { "text": "{\"done\":true}" }
                    ]
                }
            }],
            "usageMetadata": {
                "promptTokenCount": 500,
                "candidatesTokenCount": 100,
                "thoughtsTokenCount": 50,
                "cachedContentTokenCount": 200
            }
        });
        assert_eq!(parse_gemini_response(&resp).unwrap(), "{\"done\":true}");
        assert_eq!(
            parse_gemini_usage(&resp),
            Some(LlmUsage {
                prompt_tokens: 500,
                completion_tokens: 150,
                cached_tokens: 200,
            })
        );
    }

    #[test]
    fn partial_json_field_decodes_unicode_escapes_and_surrogate_pairs() {
        let raw = r#"{"thought":"x","status":"\u6b63\u5728\u70b9\u51fb \uD83D\uDE80 \u4fdd\u5b58"}"#;
        assert_eq!(
            extract_partial_json_string_field(raw, "status").as_deref(),
            Some("正在点击 🚀 保存")
        );
        // Incomplete \u escape mid-stream waits cleanly instead of garbling.
        assert_eq!(
            extract_partial_json_string_field(r#"{"status":"\u6b"#, "status"),
            None
        );
    }

    #[test]
    fn parse_locate_response_supports_1000_normalized_coordinates_and_box_2d() {
        // Explicit scale marker.
        assert_eq!(
            parse_locate_response(r#"{"found":true,"x":500,"y":500,"scale":1000}"#, 1280, 720)
                .unwrap(),
            Some((640.0, 360.0))
        );
        // Geometric detection: y=850 exceeds 720p height while within [0, 1000].
        assert_eq!(
            parse_locate_response(r#"{"found":true,"x":500,"y":850}"#, 1280, 720).unwrap(),
            Some((640.0, 612.0))
        );
        // Gemini native box_2d [ymin, xmin, ymax, xmax] in [0, 1000].
        assert_eq!(
            parse_locate_response(r#"{"found":true,"box_2d":[200,100,400,300]}"#, 1280, 720)
                .unwrap(),
            Some((256.0, 216.0))
        );
    }

    #[test]
    fn usage_parsers_and_cost_estimator_cover_all_three_protocols() {
        let oai = json!({
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 250,
                "prompt_tokens_details": { "cached_tokens": 400 }
            }
        });
        let u_oai = parse_openai_usage(&oai).unwrap();
        assert_eq!(u_oai.prompt_tokens, 1000);
        assert_eq!(u_oai.completion_tokens, 250);
        assert_eq!(u_oai.cached_tokens, 400);
        assert!(u_oai.estimate_cost_usd("gpt-4o") > 0.0);

        let ant = json!({
            "usage": {
                "input_tokens": 100,
                "cache_creation_input_tokens": 200,
                "cache_read_input_tokens": 700,
                "output_tokens": 300
            }
        });
        let u_ant = parse_anthropic_usage(&ant).unwrap();
        assert_eq!(u_ant.prompt_tokens, 1000);
        assert_eq!(u_ant.completion_tokens, 300);
        assert_eq!(u_ant.cached_tokens, 700);
        assert!(u_ant.estimate_cost_usd("claude-sonnet-4-20250514") > 0.0);
    }

    #[tokio::test]
    async fn retry_handles_429_with_retry_after_and_sse_embedded_error_and_64x64_probe() {
        use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
        use std::sync::atomic::{AtomicUsize, Ordering};
        type ProbedDims = Arc<Mutex<Option<(u32, u32)>>>;

        let attempts = Arc::new(AtomicUsize::new(0));
        let probed_dims: ProbedDims = Arc::new(Mutex::new(None));

        let app = Router::new()
            .route(
                "/retry/chat/completions",
                post({
                    let attempts = attempts.clone();
                    move |State(dims): State<ProbedDims>,
                          body: axum::Json<Value>| async move {
                        let n = attempts.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                [(RETRY_AFTER, "0")],
                                "rate limited".to_owned(),
                            );
                        }
                        // Decode attached JPEG probe if present to verify 64x64 resolution.
                        if let Some(url) = body.0["messages"][1]["content"][1]["image_url"]["url"]
                            .as_str()
                            && let Some(b64) = url.strip_prefix("data:image/jpeg;base64,")
                            && let Ok(bytes) =
                                base64::Engine::decode(&base64::prelude::BASE64_STANDARD, b64)
                            && let Ok(img) = image::load_from_memory(&bytes)
                        {
                            *dims.lock().await = Some(img.dimensions());
                        }
                        (
                            StatusCode::OK,
                            [(RETRY_AFTER, "0")],
                            json!({
                                "choices": [{"message": {"content": "OK"}}],
                                "usage": {"prompt_tokens": 120, "completion_tokens": 10}
                            })
                            .to_string(),
                        )
                    }
                }),
            )
            .route(
                "/sse-err/chat/completions",
                post(|| async {
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "text/event-stream")],
                        "data: {\"error\":{\"message\":\"upstream overloaded\"}}\n\ndata: [DONE]\n\n",
                    )
                }),
            )
            .with_state(probed_dims.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let retry_cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/retry"),
            model: "gpt-4o".into(),
            ..LlmConfig::default()
        };
        let retry_client = LlmClient::new(retry_cfg)
            .unwrap()
            .with_retry_base_delay(Duration::from_millis(5));
        let probe_res = retry_client.test_connection().await.unwrap();
        assert!(probe_res.contains("OK"), "{probe_res}");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(*probed_dims.lock().await, Some((64, 64)));

        // SSE embedded error must fail with explicit error instead of "Empty streaming response".
        let sse_cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/sse-err"),
            model: "gpt-4o".into(),
            ..LlmConfig::default()
        };
        let sse_client = LlmClient::new(sse_cfg).unwrap();
        let msg = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];
        let err = sse_client
            .chat_vision_streaming("sys", &msg, |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("upstream overloaded"), "{err}");

        server.abort();
    }

    #[test]
    fn desktop_turn_schema_and_native_tool_parsers_cover_all_three_protocols() {
        let schema = desktop_turn_tool_schema();
        let props = schema["properties"].as_object().unwrap();
        for field in ["thought", "status", "done", "summary", "actions"] {
            assert!(props.contains_key(field), "missing schema field {field}");
        }
        assert_eq!(props["thought"]["type"], "string");
        assert_eq!(props["status"]["type"], "string");
        assert_eq!(props["done"]["type"], "boolean");
        assert_eq!(props["summary"]["type"], "string");
        assert_eq!(props["actions"]["type"], "array");

        let turn_obj = json!({
            "thought": "click submit",
            "status": "点击提交",
            "done": true,
            "summary": "已点击提交",
            "actions": [{ "type": "click", "x": 120, "y": 240 }]
        });
        let turn_str = turn_obj.to_string();

        // OpenAI tool_calls string arguments take priority over content.
        let oai_tool_str = json!({
            "choices": [{
                "message": {
                    "content": "fallback text",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": DESKTOP_TURN_TOOL_NAME,
                            "arguments": turn_str,
                        }
                    }]
                }
            }]
        });
        let parsed_oai = parse_openai_response(&oai_tool_str).unwrap();
        let turn = crate::llm::prompt::parse_agent_turn(&parsed_oai).unwrap();
        assert_eq!(turn.status, "点击提交");
        assert!(turn.done);
        assert_eq!(turn.actions.len(), 1);

        // OpenAI tool_calls object arguments (some gateways return decoded object).
        let oai_tool_obj = json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [{
                        "function": { "name": DESKTOP_TURN_TOOL_NAME, "arguments": turn_obj }
                    }]
                }
            }]
        });
        let parsed_oai_obj = parse_openai_response(&oai_tool_obj).unwrap();
        assert_eq!(
            crate::llm::prompt::parse_agent_turn(&parsed_oai_obj)
                .unwrap()
                .summary
                .as_deref(),
            Some("已点击提交")
        );

        // Anthropic tool_use block takes priority over text block.
        let ant_tool = json!({
            "content": [
                { "type": "text", "text": "thinking aloud" },
                { "type": "tool_use", "id": "tu_1", "name": DESKTOP_TURN_TOOL_NAME, "input": turn_obj }
            ]
        });
        let parsed_ant = parse_anthropic_response(&ant_tool).unwrap();
        let ant_turn = crate::llm::prompt::parse_agent_turn(&parsed_ant).unwrap();
        assert_eq!(ant_turn.status, "点击提交");
        assert_eq!(ant_turn.actions.len(), 1);

        // Gemini functionCall.args takes priority over text and skips thought parts.
        let gem_tool = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "internal thought" },
                        { "functionCall": { "name": DESKTOP_TURN_TOOL_NAME, "args": turn_obj } }
                    ]
                }
            }]
        });
        let parsed_gem = parse_gemini_response(&gem_tool).unwrap();
        let gem_turn = crate::llm::prompt::parse_agent_turn(&parsed_gem).unwrap();
        assert_eq!(gem_turn.status, "点击提交");
        assert!(gem_turn.done);

        // Request attachment & stripping helpers across all three protocols.
        for provider in [
            LlmProviderKind::OpenAiCompatible,
            LlmProviderKind::Anthropic,
            LlmProviderKind::Gemini,
        ] {
            let mut req = json!({});
            attach_native_desktop_tool(provider, &mut req);
            assert!(req.get("tools").is_some(), "provider={provider:?}");
            strip_native_desktop_tool(&mut req);
            assert!(req.get("tools").is_none());
            assert!(req.get("tool_choice").is_none());
            assert!(req.get("toolConfig").is_none());
        }

        assert!(supports_native_desktop_tool(
            LlmProviderKind::OpenAiCompatible,
            "https://api.openai.com/v1"
        ));
        assert!(supports_native_desktop_tool(
            LlmProviderKind::Anthropic,
            "https://api.anthropic.com"
        ));
        assert!(supports_native_desktop_tool(
            LlmProviderKind::Gemini,
            "https://generativelanguage.googleapis.com"
        ));
        assert!(!supports_native_desktop_tool(
            LlmProviderKind::OpenAiCompatible,
            "http://127.0.0.1:11434/v1"
        ));
        assert_eq!(
            gemini_stream_endpoint("https://generativelanguage.googleapis.com", "gemini-2.5-flash"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
    }

    #[tokio::test]
    async fn anthropic_and_gemini_sse_streaming_emit_status_previews_and_extract_usage() {
        use axum::http::header::CONTENT_TYPE;

        let app = Router::new()
            .route(
                "/v1/messages",
                post(|body: axum::Json<Value>| async move {
                    assert_eq!(body.0["stream"], true);
                    let sse = concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":80}}}\n\n",
                        "event: content_block_start\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"desktop_turn\",\"input\":{}}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"thought\\\":\\\"see ok\\\",\\\"status\\\":\\\"\"}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"正在点击确认\\\",\\\"done\\\":true,\\\"summary\\\":\\\"完成\\\",\\\"actions\\\":[]}\"}}\n\n",
                        "event: content_block_stop\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":45}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );
                    (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], sse)
                }),
            )
            .route(
                "/ant-json/v1/messages",
                post(|| async {
                    axum::Json(json!({
                        "content": [{ "type": "text", "text": "{\"done\":true,\"status\":\"json-fallback\"}" }],
                        "usage": { "input_tokens": 50, "output_tokens": 12 }
                    }))
                }),
            )
            .route(
                "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
                post(|| async {
                    let sse = concat!(
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"hidden thought\"}]}}]}\n\n",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"{\\\"thought\\\":\\\"ok\\\",\\\"status\\\":\\\"正在查看屏幕\\\",\"}]}}],\"usageMetadata\":{\"promptTokenCount\":300,\"candidatesTokenCount\":10}}\n\n",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\\\"done\\\":true,\\\"summary\\\":\\\"完成\\\",\\\"actions\\\":[]}\"}]}}],\"usageMetadata\":{\"promptTokenCount\":300,\"candidatesTokenCount\":40,\"thoughtsTokenCount\":15,\"cachedContentTokenCount\":100}}\n\n"
                    );
                    (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], sse)
                }),
            )
            .route(
                "/gem-json/v1beta/models/gemini-2.5-flash:streamGenerateContent",
                post(|| async {
                    axum::Json(json!({
                        "candidates": [{
                            "content": {
                                "parts": [{
                                    "functionCall": {
                                        "name": "desktop_turn",
                                        "args": { "thought": "t", "status": "gem-fallback", "done": true, "summary": "ok", "actions": [] }
                                    }
                                }]
                            }
                        }],
                        "usageMetadata": { "promptTokenCount": 90, "candidatesTokenCount": 20 }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let msg = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];

        // 1. Anthropic SSE (tool_use input_json_delta + status preview + usage)
        let ant_cfg = LlmConfig {
            provider: LlmProviderKind::Anthropic,
            base_url: format!("http://{addr}"),
            model: "claude-sonnet-4-20250514".into(),
            ..LlmConfig::default()
        };
        let ant_client = LlmClient::new(ant_cfg).unwrap();
        let mut ant_previews = Vec::new();
        let ant_reply = ant_client
            .chat_vision_streaming_with_usage("sys", &msg, |p| ant_previews.push(p))
            .await
            .unwrap();
        assert_eq!(ant_previews, vec!["正在点击确认".to_owned()]);
        assert_eq!(
            ant_reply.usage,
            Some(LlmUsage {
                prompt_tokens: 200,
                completion_tokens: 45,
                cached_tokens: 80,
            })
        );
        let parsed_ant = crate::llm::prompt::parse_agent_turn(&ant_reply.text).unwrap();
        assert!(parsed_ant.done);
        assert_eq!(parsed_ant.status, "正在点击确认");

        // 2. Anthropic non-SSE JSON fallback
        let ant_json_cfg = LlmConfig {
            provider: LlmProviderKind::Anthropic,
            base_url: format!("http://{addr}/ant-json"),
            model: "claude-sonnet-4-20250514".into(),
            ..LlmConfig::default()
        };
        let ant_json_reply = LlmClient::new(ant_json_cfg)
            .unwrap()
            .chat_vision_streaming_with_usage("sys", &msg, |_| {})
            .await
            .unwrap();
        assert!(ant_json_reply.text.contains("json-fallback"));
        assert_eq!(ant_json_reply.usage.unwrap().prompt_tokens, 50);

        // 3. Gemini SSE (skips thought parts + emits status preview + captures final usageMetadata)
        let gem_cfg = LlmConfig {
            provider: LlmProviderKind::Gemini,
            base_url: format!("http://{addr}"),
            model: "gemini-2.5-flash".into(),
            ..LlmConfig::default()
        };
        let gem_client = LlmClient::new(gem_cfg).unwrap();
        let mut gem_previews = Vec::new();
        let gem_reply = gem_client
            .chat_vision_streaming_with_usage("sys", &msg, |p| gem_previews.push(p))
            .await
            .unwrap();
        assert_eq!(gem_previews, vec!["正在查看屏幕".to_owned()]);
        assert!(!gem_reply.text.contains("hidden thought"));
        assert_eq!(
            gem_reply.usage,
            Some(LlmUsage {
                prompt_tokens: 300,
                completion_tokens: 55,
                cached_tokens: 100,
            })
        );
        let parsed_gem = crate::llm::prompt::parse_agent_turn(&gem_reply.text).unwrap();
        assert!(parsed_gem.done);

        // 4. Gemini non-SSE JSON fallback with functionCall.args
        let gem_json_cfg = LlmConfig {
            provider: LlmProviderKind::Gemini,
            base_url: format!("http://{addr}/gem-json"),
            model: "gemini-2.5-flash".into(),
            ..LlmConfig::default()
        };
        let gem_json_reply = LlmClient::new(gem_json_cfg)
            .unwrap()
            .chat_vision_streaming_with_usage("sys", &msg, |_| {})
            .await
            .unwrap();
        assert!(gem_json_reply.text.contains("gem-fallback"));
        assert_eq!(gem_json_reply.usage.unwrap().prompt_tokens, 90);

        server.abort();
    }

    #[tokio::test]
    async fn native_tool_http_400_automatically_strips_tools_retries_and_latches_downgrade() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(calls): State<Arc<AtomicUsize>>, body: axum::Json<Value>| async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        if body.0.get("tools").is_some() {
                            return (
                                StatusCode::BAD_REQUEST,
                                "model does not support tool calling / function schema".to_owned(),
                            );
                        }
                        (
                            StatusCode::OK,
                            json!({
                                "choices": [{ "message": { "content": "{\"done\":true,\"status\":\"ok\"}" } }]
                            })
                            .to_string(),
                        )
                    },
                ),
            )
            .with_state(calls.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/v1"),
            model: "small-local-model".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(cfg).unwrap();
        let msg = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];

        // Explicitly invoke with attach_tools=true: 1st call gets 400 -> strips tools -> 2nd succeeds & latches.
        let reply = client
            .chat_vision_with_options("sys", &msg, 256, true)
            .await
            .unwrap();
        assert!(reply.text.contains("\"done\":true"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(client.native_tools_disabled.load(Ordering::Relaxed));

        // Subsequent call remembers downgrade via should_attach_native_tools() == false.
        assert!(!client.should_attach_native_tools());

        server.abort();
    }

    #[test]
    fn enterprise_policy_blocks_unauthorized_endpoint_host() {
        let policy = crate::policy::EnterprisePolicy {
            allowed_base_url_hosts: vec!["api.openai.com".into(), "*.corp.internal".into()],
            ..Default::default()
        };
        assert!(policy.check_endpoint("https://api.openai.com/v1").is_ok());
        assert!(policy.check_endpoint("https://gw.corp.internal/v1").is_ok());
        assert!(policy.check_endpoint("https://evil.example.com/v1").is_err());
    }

    #[test]
    fn openai_request_emits_reasoning_effort_and_service_tier_safely() {
        let msgs = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];

        // Explicit xhigh + fast ("priority") on reasoning model.
        let cfg = LlmConfig {
            model: "o3".into(),
            reasoning_effort: "xhigh".into(),
            service_tier: "fast".into(),
            ..LlmConfig::default()
        };
        let body = build_openai_request(&cfg, "sys", &msgs, 1024);
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert_eq!(body["service_tier"], "priority");
        assert_eq!(body["max_completion_tokens"], 1024);
        assert!(body.get("temperature").is_none());

        // Flex tier on gpt-5 with low reasoning effort.
        let flex_cfg = LlmConfig {
            model: "gpt-5".into(),
            reasoning_effort: "low".into(),
            service_tier: "flex".into(),
            ..LlmConfig::default()
        };
        let flex_body = build_openai_request(&flex_cfg, "sys", &msgs, 512);
        assert_eq!(flex_body["reasoning_effort"], "low");
        assert_eq!(flex_body["service_tier"], "flex");

        // Realtime game mode without explicit effort must NOT inject reasoning_effort, and "default" omits tier.
        let game_cfg = LlmConfig {
            model: "gpt-4o".into(),
            realtime_game_mode: true,
            reasoning_effort: String::new(),
            service_tier: "default".into(),
            ..LlmConfig::default()
        };
        let game_body = build_openai_request(&game_cfg, "sys", &msgs, 512);
        assert!(game_body.get("reasoning_effort").is_none());
        assert!(game_body.get("service_tier").is_none());
    }

    #[test]
    fn gemini_thinking_budget_and_request_map_all_efforts_and_guard_pro() {
        assert_eq!(gemini_thinking_budget("gemini-2.5-flash", None, true), Some(0));
        assert_eq!(gemini_thinking_budget("gemini-2.5-pro", None, true), None);
        assert_eq!(gemini_thinking_budget("gemini-2.5-flash", None, false), None);

        assert_eq!(
            gemini_thinking_budget("gemini-2.5-flash", Some("none"), false),
            Some(0)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-2.5-pro", Some("none"), false),
            Some(128)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-3-pro-preview", Some("none"), false),
            Some(128)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-2.5-flash", Some("xlow"), false),
            Some(512)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-2.5-flash", Some("low"), false),
            Some(1024)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-2.5-flash", Some("medium"), false),
            Some(4096)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-2.5-pro", Some("high"), false),
            Some(8192)
        );
        assert_eq!(
            gemini_thinking_budget("gemini-3-flash", Some("xhigh"), false),
            Some(16384)
        );
        // Non-thinking Gemini 2.0 family does not receive thinkingConfig.
        assert_eq!(
            gemini_thinking_budget("gemini-2.0-flash", Some("xhigh"), false),
            None
        );

        let msgs = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];
        let mut cfg = LlmConfig::default();
        cfg.apply_preset("gemini");
        cfg.model = "gemini-2.5-pro".into();
        cfg.reasoning_effort = "none".into();
        let pro_none = build_gemini_request(&cfg, "sys", &msgs, 1024);
        assert_eq!(
            pro_none["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            128
        );

        cfg.model = "gemini-3-flash".into();
        cfg.reasoning_effort = "xhigh".into();
        let g3_xhigh = build_gemini_request(&cfg, "sys", &msgs, 1024);
        assert_eq!(
            g3_xhigh["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            16384
        );
    }

    #[test]
    fn anthropic_request_enables_thinking_bumps_max_tokens_and_omits_temperature() {
        let msgs = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];
        let mut cfg = LlmConfig::default();
        cfg.apply_preset("anthropic");

        // Unset or "none" leaves thinking off and keeps temperature & max_tokens.
        for effort in ["", "none"] {
            cfg.reasoning_effort = effort.into();
            let body = build_anthropic_request(&cfg, "sys", &msgs, 1024);
            assert!(body.get("thinking").is_none(), "effort={effort}");
            assert!(body.get("temperature").is_some(), "effort={effort}");
            assert_eq!(body["max_tokens"], 1024, "effort={effort}");
        }

        // Explicit efforts map budget_tokens, bump max_tokens >= budget + 1024, and omit temperature.
        for (effort, expected_budget) in [
            ("xlow", 1024u32),
            ("low", 2048),
            ("medium", 4096),
            ("high", 8192),
            ("xhigh", 12288),
        ] {
            cfg.reasoning_effort = effort.into();
            let body = build_anthropic_request(&cfg, "sys", &msgs, 1024);
            assert_eq!(body["thinking"]["type"], "enabled", "effort={effort}");
            assert_eq!(
                body["thinking"]["budget_tokens"], expected_budget,
                "effort={effort}"
            );
            assert_eq!(
                body["max_tokens"],
                expected_budget + 1024,
                "effort={effort}"
            );
            assert!(body.get("temperature").is_none(), "effort={effort}");
        }

        // Existing larger max_tokens is preserved rather than shrunk.
        cfg.reasoning_effort = "high".into();
        let big = build_anthropic_request(&cfg, "sys", &msgs, 20_000);
        assert_eq!(big["max_tokens"], 20_000);
        assert_eq!(big["thinking"]["budget_tokens"], 8192);

        // Anthropic SSE accumulator cleanly skips thinking_delta / signature_delta chunks.
        let mut acc = AnthropicSseAccumulator::default();
        let mut previews = Vec::new();
        assert!(
            acc.feed_line(
                br#"data: {"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"secret thoughts","text":"ignore"}}"#,
                &mut |p| previews.push(p),
            )
            .is_none()
        );
        assert!(
            acc.feed_line(
                br#"data: {"type":"content_block_delta","delta":{"type":"signature_delta","signature":"sig123"}}"#,
                &mut |p| previews.push(p),
            )
            .is_none()
        );
        assert!(
            acc.feed_line(
                br#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"final answer"}}"#,
                &mut |p| previews.push(p),
            )
            .is_none()
        );
        assert_eq!(acc.into_reply().unwrap().text, "final answer");
        assert!(previews.is_empty());
    }

    #[test]
    fn strip_optional_tuning_fields_removes_provider_specific_fields_only() {
        let mut oai = json!({
            "model": "o3",
            "reasoning_effort": "xhigh",
            "service_tier": "priority",
            "messages": []
        });
        assert!(strip_optional_tuning_fields(
            LlmProviderKind::OpenAiCompatible,
            &mut oai
        ));
        assert!(oai.get("reasoning_effort").is_none());
        assert!(oai.get("service_tier").is_none());
        assert_eq!(oai["model"], "o3");
        assert!(!strip_optional_tuning_fields(
            LlmProviderKind::OpenAiCompatible,
            &mut oai
        ));

        let mut ant = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 9216,
            "thinking": { "type": "enabled", "budget_tokens": 8192 },
            "messages": []
        });
        assert!(strip_optional_tuning_fields(
            LlmProviderKind::Anthropic,
            &mut ant
        ));
        assert!(ant.get("thinking").is_none());
        assert_eq!(ant["max_tokens"], 9216);
        assert!(!strip_optional_tuning_fields(
            LlmProviderKind::Anthropic,
            &mut ant
        ));

        let mut gem = json!({
            "contents": [],
            "generationConfig": {
                "temperature": 0.1,
                "maxOutputTokens": 1024,
                "thinkingConfig": { "thinkingBudget": 4096 }
            }
        });
        assert!(strip_optional_tuning_fields(
            LlmProviderKind::Gemini,
            &mut gem
        ));
        assert!(gem["generationConfig"].get("thinkingConfig").is_none());
        assert_eq!(gem["generationConfig"]["maxOutputTokens"], 1024);
        assert!(!strip_optional_tuning_fields(
            LlmProviderKind::Gemini,
            &mut gem
        ));
    }

    #[tokio::test]
    async fn optional_tuning_http_400_automatically_strips_fields_and_retries_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Counters {
            oai: AtomicUsize,
            ant: AtomicUsize,
            gem: AtomicUsize,
            unrelated: AtomicUsize,
        }
        let counters = Arc::new(Counters::default());

        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State(c): State<Arc<Counters>>, body: axum::Json<Value>| async move {
                        c.oai.fetch_add(1, Ordering::SeqCst);
                        if body.0.get("reasoning_effort").is_some()
                            || body.0.get("service_tier").is_some()
                        {
                            return (
                                StatusCode::BAD_REQUEST,
                                "Unknown parameter: 'reasoning_effort' / 'service_tier'".to_owned(),
                            );
                        }
                        (
                            StatusCode::OK,
                            json!({
                                "choices": [{ "message": { "content": "oai-fallback-ok" } }]
                            })
                            .to_string(),
                        )
                    },
                ),
            )
            .route(
                "/v1/messages",
                post(
                    |State(c): State<Arc<Counters>>, body: axum::Json<Value>| async move {
                        c.ant.fetch_add(1, Ordering::SeqCst);
                        if body.0.get("thinking").is_some() {
                            return (
                                StatusCode::BAD_REQUEST,
                                "thinking is not supported for this model".to_owned(),
                            );
                        }
                        (
                            StatusCode::OK,
                            json!({
                                "content": [{ "type": "text", "text": "ant-fallback-ok" }]
                            })
                            .to_string(),
                        )
                    },
                ),
            )
            .route(
                "/v1beta/models/gemini-2.5-flash:generateContent",
                post(
                    |State(c): State<Arc<Counters>>, body: axum::Json<Value>| async move {
                        c.gem.fetch_add(1, Ordering::SeqCst);
                        if body.0["generationConfig"].get("thinkingConfig").is_some() {
                            return (
                                StatusCode::BAD_REQUEST,
                                "Invalid JSON payload: Unknown name \"thinkingConfig\"".to_owned(),
                            );
                        }
                        (
                            StatusCode::OK,
                            json!({
                                "candidates": [{ "content": { "parts": [{ "text": "gem-fallback-ok" }] } }]
                            })
                            .to_string(),
                        )
                    },
                ),
            )
            .route(
                "/unrelated/chat/completions",
                post(|State(c): State<Arc<Counters>>| async move {
                    c.unrelated.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::BAD_REQUEST,
                        "invalid image format in message".to_owned(),
                    )
                }),
            )
            .with_state(counters.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let msg = [LlmMessage {
            role: "user".into(),
            text: "hi".into(),
            image_jpeg_b64: None,
        }];

        // OpenAI non-streaming + streaming both recover transparently from tuning HTTP 400.
        let oai_cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/v1"),
            model: "o3".into(),
            reasoning_effort: "xhigh".into(),
            service_tier: "fast".into(),
            ..LlmConfig::default()
        };
        let oai_client = LlmClient::new(oai_cfg).unwrap();
        assert_eq!(
            oai_client.chat_vision("sys", &msg).await.unwrap(),
            "oai-fallback-ok"
        );
        assert_eq!(counters.oai.load(Ordering::SeqCst), 2);
        assert_eq!(
            oai_client
                .chat_vision_streaming("sys", &msg, |_| {})
                .await
                .unwrap(),
            "oai-fallback-ok"
        );
        assert_eq!(counters.oai.load(Ordering::SeqCst), 4);

        // Anthropic strips `thinking` on HTTP 400 and retries once.
        let ant_cfg = LlmConfig {
            provider: LlmProviderKind::Anthropic,
            base_url: format!("http://{addr}/v1"),
            model: "claude-sonnet-4-20250514".into(),
            reasoning_effort: "high".into(),
            ..LlmConfig::default()
        };
        let ant_client = LlmClient::new(ant_cfg).unwrap();
        assert_eq!(
            ant_client.chat_vision("sys", &msg).await.unwrap(),
            "ant-fallback-ok"
        );
        assert_eq!(counters.ant.load(Ordering::SeqCst), 2);

        // Gemini strips `generationConfig.thinkingConfig` on HTTP 400 and retries once.
        let gem_cfg = LlmConfig {
            provider: LlmProviderKind::Gemini,
            base_url: format!("http://{addr}"),
            model: "gemini-2.5-flash".into(),
            reasoning_effort: "medium".into(),
            ..LlmConfig::default()
        };
        let gem_client = LlmClient::new(gem_cfg).unwrap();
        assert_eq!(
            gem_client.chat_vision("sys", &msg).await.unwrap(),
            "gem-fallback-ok"
        );
        assert_eq!(counters.gem.load(Ordering::SeqCst), 2);

        // Unrelated HTTP 400 (not about tuning fields) must NOT trigger a retry.
        let bad_cfg = LlmConfig {
            provider: LlmProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/unrelated"),
            model: "o3".into(),
            reasoning_effort: "xhigh".into(),
            ..LlmConfig::default()
        };
        let bad_client = LlmClient::new(bad_cfg).unwrap();
        assert!(bad_client.chat_vision("sys", &msg).await.is_err());
        assert_eq!(counters.unrelated.load(Ordering::SeqCst), 1);

        server.abort();
    }
}
