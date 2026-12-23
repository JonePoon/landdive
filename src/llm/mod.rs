//! Native multi-LLM visual desktop agent, instant local routing, protocol clients, safety guardrails, and STT.
pub mod agent;
pub mod client;
pub mod config;
pub mod instant;
pub mod live;
pub mod prompt;
pub mod safety;
pub mod stream;
pub mod stt;

pub use client::{LlmReply, LlmUsage};
pub use config::{
    AgentMode, GrounderConfig, LlmConfig, LlmProviderKind, PROVIDER_PRESETS, ProviderPreset,
    STT_PRESETS, SttBackendKind, SttConfig, SttPreset, find_preset, find_stt_preset,
};
