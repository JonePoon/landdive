//! Core data models, verdicts, task cards, DAG validation, and status snapshots for the Landdive Crew.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::llm::AgentMode;

/// Four-state engineering verdict.
///
/// Invariant: [`Verdict::NotVerified`] must NEVER be treated as [`Verdict::Pass`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
    NotVerified,
    Blocked,
}

impl Verdict {
    /// Chinese display label for UI and reports.
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Pass => "通过",
            Self::Fail => "不通过",
            Self::NotVerified => "待补验",
            Self::Blocked => "阻塞",
        }
    }

    pub fn is_pass(self) -> bool {
        matches!(self, Self::Pass)
    }
}

/// Scripted acceptance gate specification for a [`CrewTask`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcceptanceSpec {
    pub name: String,
    pub command: String,
    pub timeout_secs: Option<u64>,
    pub min_tests: Option<usize>,
}

impl Default for AcceptanceSpec {
    fn default() -> Self {
        Self {
            name: "acceptance".to_owned(),
            command: String::new(),
            timeout_secs: None,
            min_tests: None,
        }
    }
}

/// Recorded evidence and verdict from running a single [`AcceptanceSpec`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictRecord {
    pub name: String,
    pub verdict: Verdict,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub passed_tests: Option<u64>,
    pub evidence_excerpt: String,
    pub reason: String,
}

fn default_owner() -> String {
    "builder".to_owned()
}

/// Five-field engineering task card (`goal`, `write_scope`, `requirements`, `acceptance`, `boundaries`).
///
/// An empty `write_scope` means the task is strictly read-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrewTask {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub write_scope: Vec<PathBuf>,
    pub requirements: Vec<String>,
    pub acceptance: Vec<AcceptanceSpec>,
    pub boundaries: Vec<String>,
    pub depends_on: Vec<String>,
    #[serde(default = "default_owner")]
    pub owner: String,
}

impl Default for CrewTask {
    fn default() -> Self {
        Self {
            id: "task-1".to_owned(),
            title: String::new(),
            goal: String::new(),
            write_scope: Vec::new(),
            requirements: Vec::new(),
            acceptance: Vec::new(),
            boundaries: Vec::new(),
            depends_on: Vec::new(),
            owner: default_owner(),
        }
    }
}

impl CrewTask {
    /// Convenience constructor wrapping a free-form goal into a single task card.
    pub fn from_goal(goal: &str) -> Self {
        let trimmed = goal.trim();
        let title: String = trimmed.chars().take(60).collect();
        Self {
            id: "task-1".to_owned(),
            title: if title.is_empty() {
                "工程任务".to_owned()
            } else {
                title
            },
            goal: trimmed.to_owned(),
            write_scope: Vec::new(),
            requirements: Vec::new(),
            acceptance: Vec::new(),
            boundaries: Vec::new(),
            depends_on: Vec::new(),
            owner: default_owner(),
        }
    }
}

/// Lifecycle state of an individual [`CrewTask`].
///
/// [`TaskStatus::Unverified`] ("待补验") is strictly distinct from [`TaskStatus::Done`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Ready,
    Running,
    Reviewing,
    Verifying,
    Done,
    Unverified,
    Failed,
    Blocked,
    Cancelled,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Unverified | Self::Failed | Self::Blocked | Self::Cancelled
        )
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Pending => "等待中",
            Self::Ready => "就绪",
            Self::Running => "执行中",
            Self::Reviewing => "审查中",
            Self::Verifying => "验收中",
            Self::Done => "已完成",
            Self::Unverified => "待补验",
            Self::Failed => "失败",
            Self::Blocked => "阻塞",
            Self::Cancelled => "已取消",
        }
    }
}

/// Overall state of a [`crate::crew::CrewOrchestrator`] run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrewRunState {
    #[default]
    Idle,
    Running,
    Paused,
    Completed,
    CompletedWithIssues,
    Stopped,
}

/// Read-only view of a task's progress for UI/MCP snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusView {
    pub id: String,
    pub title: String,
    pub owner: String,
    pub status: TaskStatus,
    pub attempt: u32,
    pub last_verdict: Option<Verdict>,
    pub verdicts: Vec<VerdictRecord>,
    pub notes: Vec<String>,
}

/// Real-time event emitted by [`crate::crew::CrewOrchestrator::subscribe`].
///
/// Contains text summaries only (never raw screenshots or API keys).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrewEvent {
    pub timestamp_unix: u64,
    pub kind: String,
    pub task_id: Option<String>,
    pub bot_id: Option<String>,
    pub message: String,
}

impl CrewEvent {
    pub fn new(
        kind: impl Into<String>,
        task_id: Option<String>,
        bot_id: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        let timestamp_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            timestamp_unix,
            kind: kind.into(),
            task_id,
            bot_id,
            message: message.into(),
        }
    }
}

/// Snapshot of the current crew run returned by [`crate::crew::CrewOrchestrator::status`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrewStatus {
    pub state: CrewRunState,
    pub goal: String,
    pub restatement: Option<String>,
    pub tasks: Vec<TaskStatusView>,
    pub active_bots: Vec<String>,
    pub llm_calls: u64,
    pub recent_events: Vec<CrewEvent>,
}

/// Request payload to start a new crew run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrewStartRequest {
    pub goal: String,
    pub tasks: Vec<CrewTask>,
}

/// Runtime configuration for [`crate::crew::CrewOrchestrator`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrewConfig {
    pub workspace: PathBuf,
    pub extra_skill_dirs: Vec<PathBuf>,
    pub include_builtin_skills: bool,
    pub max_parallel_tasks: usize,
    pub max_retries_per_task: u32,
    pub max_bot_turns: usize,
    pub command_timeout_secs: u64,
    pub mode: AgentMode,
    pub require_review: bool,
    pub max_total_llm_calls: usize,
    pub planner_bot: String,
}

impl Default for CrewConfig {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            extra_skill_dirs: Vec::new(),
            include_builtin_skills: true,
            max_parallel_tasks: 2,
            max_retries_per_task: 2,
            max_bot_turns: 24,
            command_timeout_secs: 300,
            mode: AgentMode::Drive,
            require_review: true,
            max_total_llm_calls: 200,
            planner_bot: "planner".to_owned(),
        }
    }
}

/// Validated directed acyclic graph of [`CrewTask`] items.
#[derive(Clone, Debug)]
pub struct TaskDag {
    tasks: Vec<CrewTask>,
    index_by_id: HashMap<String, usize>,
}

impl TaskDag {
    /// Validate unique IDs, existing dependencies, and acyclicity (Kahn's algorithm).
    pub fn build(tasks: Vec<CrewTask>) -> Result<Self, String> {
        let mut index_by_id = HashMap::with_capacity(tasks.len());
        for (idx, task) in tasks.iter().enumerate() {
            if task.id.trim().is_empty() {
                return Err("任务卡 id 不能为空".to_owned());
            }
            if index_by_id.insert(task.id.clone(), idx).is_some() {
                return Err(format!("存在重复的任务 id: {}", task.id));
            }
        }

        let mut indegree = vec![0usize; tasks.len()];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); tasks.len()];

        for (idx, task) in tasks.iter().enumerate() {
            let mut seen_deps = HashSet::new();
            for dep in &task.depends_on {
                if !seen_deps.insert(dep.as_str()) {
                    continue;
                }
                let Some(&dep_idx) = index_by_id.get(dep) else {
                    return Err(format!("任务 `{}` 依赖了不存在的前驱 `{dep}`", task.id));
                };
                if dep_idx == idx {
                    return Err(format!("任务 `{}` 不能依赖自身", task.id));
                }
                indegree[idx] += 1;
                dependents[dep_idx].push(idx);
            }
        }

        let mut queue: VecDeque<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(i, &deg)| (deg == 0).then_some(i))
            .collect();
        let mut visited = 0usize;
        while let Some(node) = queue.pop_front() {
            visited += 1;
            for &next in &dependents[node] {
                indegree[next] -= 1;
                if indegree[next] == 0 {
                    queue.push_back(next);
                }
            }
        }

        if visited != tasks.len() {
            return Err("任务依赖图存在循环依赖（环）".to_owned());
        }

        Ok(Self { tasks, index_by_id })
    }

    pub fn tasks(&self) -> &[CrewTask] {
        &self.tasks
    }

    pub fn get(&self, id: &str) -> Option<&CrewTask> {
        self.index_by_id.get(id).map(|&idx| &self.tasks[idx])
    }

    /// Return IDs of tasks currently in `Pending` or `Ready` whose dependencies are all
    /// `Done` or `Unverified` (note: tasks with `Failed`/`Blocked`/`Cancelled` dependencies
    /// are NOT returned here; the orchestrator marks them `Blocked`).
    pub fn ready_task_ids(&self, statuses: &HashMap<String, TaskStatus>) -> Vec<String> {
        let mut ready = Vec::new();
        for task in &self.tasks {
            let status = statuses
                .get(&task.id)
                .copied()
                .unwrap_or(TaskStatus::Pending);
            if !matches!(status, TaskStatus::Pending | TaskStatus::Ready) {
                continue;
            }
            let deps_satisfied = task.depends_on.iter().all(|dep| {
                matches!(
                    statuses.get(dep).copied(),
                    Some(TaskStatus::Done | TaskStatus::Unverified)
                )
            });
            if deps_satisfied {
                ready.push(task.id.clone());
            }
        }
        ready
    }

    /// Return the first blocking predecessor ID if any dependency terminated with
    /// `Failed`, `Blocked`, or `Cancelled`.
    pub fn blocking_dependency(
        &self,
        task_id: &str,
        statuses: &HashMap<String, TaskStatus>,
    ) -> Option<String> {
        let task = self.get(task_id)?;
        for dep in &task.depends_on {
            if matches!(
                statuses.get(dep).copied(),
                Some(TaskStatus::Failed | TaskStatus::Blocked | TaskStatus::Cancelled)
            ) {
                return Some(dep.clone());
            }
        }
        None
    }
}
