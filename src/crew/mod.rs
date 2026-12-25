//! Multi-bot engineering crew orchestration, `SKILL.md` loading, scripted acceptance gates,
//! and live session steering for Landdive.

pub mod bot;
pub mod cli_worker;
pub mod control;
pub mod engine;
pub mod exec;
pub mod locks;
pub mod orchestrator;
pub mod skills_md;
pub mod types;

#[cfg(test)]
mod tests;

pub use bot::{
    BotExecutorKind, BotPermissions, BotRunContext, BotRunReport, BotRunner, BotSpec,
    CrewRuntimeHandle, default_bot_roster,
};
pub use control::{ControlDirective, parse_control_directive};
pub use engine::{
    MockBotRunner, NativeBotRunner, extract_first_balanced_json, parse_model_turn,
};
pub use exec::{
    ExecOutcome, evaluate_command_result, is_mutating_shell_command, run_acceptance,
    run_shell_command,
};
pub use locks::{
    FileLockTable, normalize_rel_path, path_in_scope, path_in_scope_with_case, scope_cmp_key,
};
pub use orchestrator::{CrewOrchestrator, global_slot, parse_task_cards_json};
pub use skills_md::{SkillEntry, SkillFrontmatter, SkillLibrary, SkillSummary, parse_frontmatter};
pub use types::{
    AcceptanceSpec, CrewConfig, CrewEvent, CrewRunState, CrewStartRequest, CrewStatus, CrewTask,
    TaskDag, TaskStatus, TaskStatusView, Verdict, VerdictRecord,
};
