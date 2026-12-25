//! Bot definitions, default 6-bot engineering roster, and runner traits.

use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    crew::{
        locks::FileLockTable,
        skills_md::SkillLibrary,
        types::{CrewEvent, CrewTask},
    },
    llm::{AgentMode, LlmConfig},
};

/// File and command execution permissions for a bot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotPermissions {
    pub write_files: bool,
    pub run_commands: bool,
}

/// Execution backend for a bot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotExecutorKind {
    #[default]
    Native,
    CodexCli,
    ClaudeCli,
    PiCli,
}

/// Specification of a single engineering bot in the crew roster.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotSpec {
    pub id: String,
    pub name: String,
    pub role: String,
    pub system_prompt: String,
    pub model_override: Option<String>,
    pub base_url_override: Option<String>,
    pub api_key_env: Option<String>,
    pub executor: BotExecutorKind,
    pub skill_ids: Vec<String>,
    pub permissions: BotPermissions,
    pub enabled: bool,
}

impl Default for BotSpec {
    fn default() -> Self {
        Self {
            id: "builder".to_owned(),
            name: "开发执行".to_owned(),
            role: "builder".to_owned(),
            system_prompt: String::new(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: Vec::new(),
            permissions: BotPermissions::default(),
            enabled: true,
        }
    }
}

/// Default 6-bot engineering crew roster.
pub fn default_bot_roster() -> Vec<BotSpec> {
    vec![
        BotSpec {
            id: "planner".to_owned(),
            name: "主控规划".to_owned(),
            role: "planner".to_owned(),
            system_prompt: "你是主控规划工程师（Planner）。首句先用自己的话复述用户目标与最小改动边界，\
                先明确数据结构与不变量，再将需求拆解为包含五字段（目标、可写范围 write_scope、要求、\
                真实可执行验收命令 acceptance、边界）的任务卡 JSON 数组。只读分析，不直接改代码。"
                .to_owned(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: vec![
                "poteto-mode-core".to_owned(),
                "mstack-think-spec".to_owned(),
            ],
            permissions: BotPermissions {
                write_files: false,
                run_commands: true,
            },
            enabled: true,
        },
        BotSpec {
            id: "builder".to_owned(),
            name: "开发执行".to_owned(),
            role: "builder".to_owned(),
            system_prompt: "你是开发执行工程师（Builder）。首句先复述任务目标与最小改动范围。\
                严格只在任务卡 write_scope 内修改文件，优先 TDD 写测试再实现，绝不删除测试或放宽断言来凑通过。\
                完成后调用 finish 汇报变更摘要与修改的文件列表。"
                .to_owned(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: vec![
                "mstack-build-tdd".to_owned(),
                "poteto-principles".to_owned(),
            ],
            permissions: BotPermissions {
                write_files: true,
                run_commands: true,
            },
            enabled: true,
        },
        BotSpec {
            id: "reviewer".to_owned(),
            name: "独立审查".to_owned(),
            role: "reviewer".to_owned(),
            system_prompt: "你是独立代码审查工程师（Reviewer）。你运行在独立上下文中，不盲信开发自述。\
                重点检查：逻辑 bug、越界改动、被删改或弱化的测试、未满足的任务要求与边界。\
                结束时通过 finish 的 summary 输出严格 JSON：{\"approve\": true/false, \"issues\": [...], \"summary\": \"...\"}。"
                .to_owned(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: vec![
                "mstack-verify-review".to_owned(),
                "poteto-principles".to_owned(),
            ],
            permissions: BotPermissions {
                write_files: false,
                run_commands: true,
            },
            enabled: true,
        },
        BotSpec {
            id: "verifier".to_owned(),
            name: "独立验收".to_owned(),
            role: "verifier".to_owned(),
            system_prompt: "你是独立验收工程师（Verifier）。只读检查代码并复核真实命令与测试证据，\
                按四态裁决（通过/不通过/待补验/阻塞）给出客观验收意见。0 条用例或未跑真实路径只能判待补验。"
                .to_owned(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: vec!["mstack-verify-review".to_owned()],
            permissions: BotPermissions {
                write_files: false,
                run_commands: true,
            },
            enabled: true,
        },
        BotSpec {
            id: "governor".to_owned(),
            name: "工程治理看门狗".to_owned(),
            role: "governor".to_owned(),
            system_prompt: "你是工程治理看门狗（Governor）。依据 poteto R1/R2/R3 原则与 scope-lock 规则，\
                检查文档膨胀、隐式不变量、测试退化与越界修改，只读审查并提出具体可执行改进。"
                .to_owned(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: vec![
                "poteto-governance".to_owned(),
                "mstack-scope-lock".to_owned(),
            ],
            permissions: BotPermissions {
                write_files: false,
                run_commands: true,
            },
            enabled: true,
        },
        BotSpec {
            id: "researcher".to_owned(),
            name: "代码调研".to_owned(),
            role: "researcher".to_owned(),
            system_prompt: "你是代码调研工程师（Researcher）。只读梳理代码结构、调用链与数据流，\
                为规划与开发提供准确的事实依据与文件路径引用。"
                .to_owned(),
            model_override: None,
            base_url_override: None,
            api_key_env: None,
            executor: BotExecutorKind::Native,
            skill_ids: vec!["poteto-mode-core".to_owned()],
            permissions: BotPermissions {
                write_files: false,
                run_commands: true,
            },
            enabled: true,
        },
    ]
}

/// Output report returned by a [`BotRunner`] after completing one bot invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotRunReport {
    pub summary: String,
    pub restatement: Option<String>,
    pub files_changed: Vec<String>,
    pub open_issues: Vec<String>,
    pub llm_calls: u64,
    pub stopped: bool,
    pub budget_exhausted: bool,
}

/// Runtime context passed to [`BotRunner::run_turn`].
#[derive(Clone, Debug)]
pub struct BotRunContext {
    pub bot: BotSpec,
    pub task: CrewTask,
    pub workspace: PathBuf,
    pub mode: AgentMode,
    pub base_llm: LlmConfig,
    pub skill_bundle: String,
    pub initial_prompt: String,
    pub max_turns: usize,
    pub command_timeout_secs: u64,
    pub skill_library: Arc<SkillLibrary>,
    pub locks: Arc<FileLockTable>,
}

/// Live control & telemetry bridge exposed to [`BotRunner`] implementations.
pub trait CrewRuntimeHandle: Send + Sync {
    /// Returns `true` if the run has been stopped/cancelled.
    fn is_stopped(&self) -> bool;

    /// Returns the root cancellation token for `tokio::select!` on HTTP/subprocess calls.
    fn cancel_token(&self) -> tokio_util::sync::CancellationToken;

    /// Suspend while the orchestrator is paused; returns `false` if stopped while waiting.
    fn wait_if_paused<'a>(&'a self) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

    /// Non-blocking drain of newly arrived steering messages for `bot_id` (both targeted and global).
    fn drain_steering(&self, bot_id: &str) -> Vec<String>;

    /// Increment global LLM call counter and return `Err` if budget is exhausted.
    fn record_llm_call(&self, count: u64) -> Result<(), String>;

    /// Emit a structured text-only event to the orchestrator's event stream.
    fn emit_event(&self, event: CrewEvent);
}

/// Pluggable async bot execution backend (`NativeBotRunner`, `CliBotRunner`, or `MockBotRunner`).
pub trait BotRunner: Send + Sync {
    fn run_turn<'a>(
        &'a self,
        ctx: BotRunContext,
        handle: Arc<dyn CrewRuntimeHandle>,
    ) -> Pin<Box<dyn Future<Output = Result<BotRunReport>> + Send + 'a>>;
}
