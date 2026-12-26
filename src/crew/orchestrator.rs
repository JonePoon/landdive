//! Orchestrator core: DAG scheduling, file locks, scripted acceptance gates, independent review,
//! and live session control (`steer` / `pause` / `resume` / `stop`).

use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Notify, broadcast},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    crew::{
        bot::{BotRunContext, BotRunner, BotSpec, CrewRuntimeHandle, default_bot_roster},
        control::{ControlDirective, parse_control_directive},
        engine::{NativeBotRunner, extract_first_balanced_json},
        exec::run_acceptance,
        locks::{FileLockTable, normalize_rel_path, path_in_scope},
        skills_md::{SkillLibrary, SkillSummary},
        types::{
            CrewConfig, CrewEvent, CrewRunState, CrewStartRequest, CrewStatus, CrewTask,
            TaskDag, TaskStatus, TaskStatusView, Verdict,
        },
    },
    llm::{LlmConfig, config::redact_secret},
    policy::{apply_policy_to_llm_config, check_endpoint_allowed, load_active_policy},
};

const MAX_EVENTS_KEPT: usize = 100;
const MAX_SNAPSHOT_FILES: usize = 20_000;
const SNAPSHOT_SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".worktrees",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".hypothesis",
    ".tox",
    ".nox",
    ".cache",
];

fn is_snapshot_noise_file(name: &str) -> bool {
    name.ends_with(".pyc")
        || name.ends_with(".pyo")
        || name == ".coverage"
        || name == ".DS_Store"
}

struct RunData {
    state: CrewRunState,
    goal: String,
    restatement: Option<String>,
    tasks: Vec<CrewTask>,
    views: Vec<TaskStatusView>,
    active_bots: BTreeSet<String>,
    bot_refcount: HashMap<String, usize>,
    llm_calls: u64,
    recent_events: VecDeque<CrewEvent>,
    steering_log: Vec<String>,
    global_steers: Vec<(u64, String)>,
    next_steer_seq: u64,
    bot_steer_cursor: HashMap<String, u64>,
    mailboxes: HashMap<String, VecDeque<String>>,
    active_write_scopes: HashMap<String, Vec<PathBuf>>,
    cancel: CancellationToken,
}

impl Default for RunData {
    fn default() -> Self {
        Self {
            state: CrewRunState::Idle,
            goal: String::new(),
            restatement: None,
            tasks: Vec::new(),
            views: Vec::new(),
            active_bots: BTreeSet::new(),
            bot_refcount: HashMap::new(),
            llm_calls: 0,
            recent_events: VecDeque::new(),
            steering_log: Vec::new(),
            global_steers: Vec::new(),
            next_steer_seq: 0,
            bot_steer_cursor: HashMap::new(),
            mailboxes: HashMap::new(),
            active_write_scopes: HashMap::new(),
            cancel: CancellationToken::new(),
        }
    }
}

pub struct Inner {
    config: CrewConfig,
    base_llm: LlmConfig,
    skills: Arc<SkillLibrary>,
    locks: Arc<FileLockTable>,
    events: broadcast::Sender<CrewEvent>,
    runner: Arc<dyn BotRunner>,
    roster: Vec<BotSpec>,
    data: Mutex<RunData>,
    pause_notify: Notify,
}

impl Inner {
    fn lock_data(&self) -> std::sync::MutexGuard<'_, RunData> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(
        &self,
        kind: &str,
        task_id: Option<String>,
        bot_id: Option<String>,
        message: impl Into<String>,
    ) {
        let event = CrewEvent::new(kind, task_id, bot_id, message);
        {
            let mut d = self.lock_data();
            d.recent_events.push_back(event.clone());
            while d.recent_events.len() > MAX_EVENTS_KEPT {
                d.recent_events.pop_front();
            }
        }
        let _ = self.events.send(event);
    }

    fn inc_bot(&self, bot_id: &str) {
        let mut d = self.lock_data();
        *d.bot_refcount.entry(bot_id.to_owned()).or_insert(0) += 1;
        d.active_bots.insert(bot_id.to_owned());
    }

    fn dec_bot(&self, bot_id: &str) {
        let mut d = self.lock_data();
        if let Some(count) = d.bot_refcount.get_mut(bot_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                d.bot_refcount.remove(bot_id);
                d.active_bots.remove(bot_id);
            }
        }
    }

    fn set_view<F: FnOnce(&mut TaskStatusView)>(&self, task_id: &str, f: F) {
        let mut d = self.lock_data();
        if let Some(view) = d.views.iter_mut().find(|v| v.id == task_id) {
            f(view);
        }
    }

    fn add_note(&self, task_id: &str, note: impl Into<String>) {
        let note = note.into();
        self.set_view(task_id, move |v| {
            v.notes.push(note);
            if v.notes.len() > 40 {
                v.notes.remove(0);
            }
        });
    }

    fn set_task_status(&self, task_id: &str, status: TaskStatus) {
        self.set_view(task_id, |v| v.status = status);
        self.emit(
            "task_status",
            Some(task_id.to_owned()),
            None,
            format!("任务 `{task_id}` 状态变为 {}", status.label_zh()),
        );
    }

    fn task_views(&self) -> Vec<TaskStatusView> {
        self.lock_data().views.clone()
    }

    fn snapshot_statuses(&self) -> HashMap<String, TaskStatus> {
        let d = self.lock_data();
        d.views
            .iter()
            .map(|v| (v.id.clone(), v.status))
            .collect()
    }

    fn all_tasks_terminal(&self) -> bool {
        let d = self.lock_data();
        !d.views.is_empty() && d.views.iter().all(|v| v.status.is_terminal())
    }

    fn current_cancel_token(&self) -> CancellationToken {
        self.lock_data().cancel.clone()
    }

    fn active_scope_union(&self) -> Vec<PathBuf> {
        let d = self.lock_data();
        d.active_write_scopes
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect()
    }

    async fn wait_if_paused_async(&self) -> bool {
        loop {
            let notified = self.pause_notify.notified();
            let cancel = {
                let d = self.lock_data();
                if d.cancel.is_cancelled() || d.state == CrewRunState::Stopped {
                    return false;
                }
                if d.state != CrewRunState::Paused {
                    return true;
                }
                d.cancel.clone()
            };
            tokio::select! {
                _ = notified => {}
                _ = cancel.cancelled() => return false,
            }
        }
    }
}

impl CrewRuntimeHandle for Inner {
    fn is_stopped(&self) -> bool {
        let d = self.lock_data();
        d.cancel.is_cancelled() || d.state == CrewRunState::Stopped
    }

    fn cancel_token(&self) -> CancellationToken {
        self.current_cancel_token()
    }

    fn wait_if_paused<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(self.wait_if_paused_async())
    }

    fn drain_steering(&self, bot_id: &str) -> Vec<String> {
        let mut d = self.lock_data();
        let cursor = d.bot_steer_cursor.get(bot_id).copied().unwrap_or(0);
        let mut out: Vec<String> = d
            .global_steers
            .iter()
            .filter(|(seq, _)| *seq > cursor)
            .map(|(_, text)| text.clone())
            .collect();
        if let Some(max_seq) = d.global_steers.last().map(|(seq, _)| *seq) {
            d.bot_steer_cursor
                .insert(bot_id.to_owned(), max_seq.max(cursor));
        }
        if let Some(queue) = d.mailboxes.get_mut(bot_id) {
            out.extend(queue.drain(..));
        }
        out
    }

    fn record_llm_call(&self, count: u64) -> std::result::Result<(), String> {
        let mut d = self.lock_data();
        d.llm_calls = d.llm_calls.saturating_add(count);
        if d.llm_calls > self.config.max_total_llm_calls as u64 {
            return Err(format!(
                "已达到全局 LLM 调用预算熔断上限（{} 次）",
                self.config.max_total_llm_calls
            ));
        }
        Ok(())
    }

    fn emit_event(&self, event: CrewEvent) {
        {
            let mut d = self.lock_data();
            d.recent_events.push_back(event.clone());
            while d.recent_events.len() > MAX_EVENTS_KEPT {
                d.recent_events.pop_front();
            }
        }
        let _ = self.events.send(event);
    }
}

struct TaskRuntimeGuard {
    inner: Arc<Inner>,
    task_id: String,
    bot_ids: Vec<String>,
}

impl Drop for TaskRuntimeGuard {
    fn drop(&mut self) {
        self.inner.locks.release(&self.task_id);
        {
            let mut d = self.inner.lock_data();
            d.active_write_scopes.remove(&self.task_id);
        }
        for bot_id in &self.bot_ids {
            self.inner.dec_bot(bot_id);
        }
    }
}

fn initial_task_view(task: &CrewTask) -> TaskStatusView {
    TaskStatusView {
        id: task.id.clone(),
        title: if task.title.trim().is_empty() {
            task.goal.chars().take(60).collect()
        } else {
            task.title.clone()
        },
        owner: task.owner.clone(),
        status: TaskStatus::Pending,
        attempt: 0,
        last_verdict: None,
        verdicts: Vec::new(),
        notes: Vec::new(),
    }
}

/// Multi-bot engineering orchestrator handle (cheap to clone; shares process-local state).
#[derive(Clone)]
pub struct CrewOrchestrator {
    inner: Arc<Inner>,
}

impl CrewOrchestrator {
    /// Construct an orchestrator using the default [`NativeBotRunner`] and default 6-bot roster.
    pub fn new(base_llm: LlmConfig, config: CrewConfig) -> Result<Self> {
        Self::with_runner(base_llm, config, Arc::new(NativeBotRunner))
    }

    /// Construct an orchestrator with a custom [`BotRunner`] (e.g. `MockBotRunner` for offline tests).
    pub fn with_runner(
        base_llm: LlmConfig,
        mut config: CrewConfig,
        runner: Arc<dyn BotRunner>,
    ) -> Result<Self> {
        if !config.workspace.is_dir() {
            bail!("Crew 工作区不存在或不是目录：{}", config.workspace.display());
        }
        config.max_parallel_tasks = config.max_parallel_tasks.clamp(1, 8);
        if let Some(forced) = load_active_policy().force_agent_mode {
            config.mode = forced;
        }
        let mut base_llm = base_llm;
        apply_policy_to_llm_config(&mut base_llm);
        check_endpoint_allowed(&base_llm.base_url)?;

        let skills = Arc::new(SkillLibrary::discover(
            &config.workspace,
            &config.extra_skill_dirs,
            config.include_builtin_skills,
        ));
        let (tx, _) = broadcast::channel(512);

        Ok(Self {
            inner: Arc::new(Inner {
                config,
                base_llm,
                skills,
                locks: Arc::new(FileLockTable::new()),
                events: tx,
                runner,
                roster: default_bot_roster(),
                data: Mutex::new(RunData::default()),
                pause_notify: Notify::new(),
            }),
        })
    }

    /// Start a crew run in the background (non-blocking). Rejects starting while already running/paused.
    pub fn start(&self, req: CrewStartRequest) -> std::result::Result<(), String> {
        if !req.tasks.is_empty() {
            TaskDag::build(req.tasks.clone())
                .map_err(|e| format!("任务 DAG 非法：{e}"))?;
        }
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| "CrewOrchestrator::start 必须在 Tokio runtime 上下文中调用".to_owned())?;

        {
            let mut d = self.inner.lock_data();
            if matches!(d.state, CrewRunState::Running | CrewRunState::Paused) {
                return Err("已有正在运行的工程任务，请先停止或等待完成".to_owned());
            }
            d.state = CrewRunState::Running;
            d.goal = req.goal.clone();
            d.restatement = None;
            d.tasks = req.tasks.clone();
            d.views = req.tasks.iter().map(initial_task_view).collect();
            d.active_bots.clear();
            d.bot_refcount.clear();
            d.llm_calls = 0;
            d.recent_events.clear();
            d.active_write_scopes.clear();
            d.bot_steer_cursor.clear();
            d.cancel = CancellationToken::new();
        }
        self.inner.locks.release_all();
        self.inner.emit(
            "run_started",
            None,
            None,
            format!("Crew 开始执行目标：{}", req.goal),
        );

        let inner = self.inner.clone();
        rt.spawn(async move {
            run_coordinator(inner, req).await;
        });
        Ok(())
    }

    /// Live steering / deterministic session control entry (`pause`/`resume`/`stop`/`status`,
    /// `@bot msg` targeted steering, or global broadcast steering).
    pub fn steer(&self, text: &str) -> std::result::Result<(), String> {
        match parse_control_directive(text, &self.inner.roster) {
            ControlDirective::Pause => {
                self.pause();
            }
            ControlDirective::Resume => {
                self.resume();
            }
            ControlDirective::Stop => {
                self.stop();
            }
            ControlDirective::Status => {
                let s = self.status();
                let done = s.tasks.iter().filter(|t| t.status == TaskStatus::Done).count();
                let summary = format!(
                    "当前整体状态：{:?}，任务完成 {}/{}，累计 LLM 调用 {} 次",
                    s.state,
                    done,
                    s.tasks.len(),
                    s.llm_calls
                );
                self.inner.emit("status", None, None, summary);
            }
            ControlDirective::Targeted { bot_id, message } => {
                {
                    let mut d = self.inner.lock_data();
                    d.mailboxes
                        .entry(bot_id.clone())
                        .or_default()
                        .push_back(message.clone());
                }
                self.inner.emit(
                    "steer_targeted",
                    None,
                    Some(bot_id),
                    format!("定向插话：{message}"),
                );
            }
            ControlDirective::Steer { message } => {
                {
                    let mut d = self.inner.lock_data();
                    d.next_steer_seq += 1;
                    let seq = d.next_steer_seq;
                    d.global_steers.push((seq, message.clone()));
                    if d.global_steers.len() > 100 {
                        d.global_steers.remove(0);
                    }
                    d.steering_log.push(message.clone());
                    if d.steering_log.len() > 50 {
                        d.steering_log.remove(0);
                    }
                }
                self.inner.emit("steer", None, None, format!("全局插话：{message}"));
            }
        }
        Ok(())
    }

    /// Pause the run immediately (no further LLM requests or tools while paused).
    pub fn pause(&self) {
        let changed = {
            let mut d = self.inner.lock_data();
            if d.state == CrewRunState::Running {
                d.state = CrewRunState::Paused;
                true
            } else {
                false
            }
        };
        if changed {
            self.inner.emit("pause", None, None, "已暂停 Crew 执行");
        }
    }

    /// Resume a paused run.
    pub fn resume(&self) {
        let changed = {
            let mut d = self.inner.lock_data();
            if d.state == CrewRunState::Paused {
                d.state = CrewRunState::Running;
                true
            } else {
                false
            }
        };
        if changed {
            self.inner.pause_notify.notify_waiters();
            self.inner.emit("resume", None, None, "已恢复 Crew 执行");
        }
    }

    /// Emergency stop: cancel in-flight LLM HTTP calls and subprocess trees, release file locks.
    pub fn stop(&self) {
        let (cancel, changed) = {
            let mut d = self.inner.lock_data();
            let changed = d.state != CrewRunState::Stopped;
            d.state = CrewRunState::Stopped;
            for view in &mut d.views {
                if !view.status.is_terminal() {
                    view.status = TaskStatus::Cancelled;
                }
            }
            (d.cancel.clone(), changed)
        };
        cancel.cancel();
        self.inner.pause_notify.notify_waiters();
        self.inner.locks.release_all();
        if changed {
            self.inner.emit("stop", None, None, "已收到急停指令，正在终止全部任务并释放文件锁");
        }
    }

    /// Snapshot of current crew status.
    pub fn status(&self) -> CrewStatus {
        let d = self.inner.lock_data();
        CrewStatus {
            state: d.state,
            goal: d.goal.clone(),
            restatement: d.restatement.clone(),
            tasks: d.views.clone(),
            active_bots: d.active_bots.iter().cloned().collect(),
            llm_calls: d.llm_calls,
            recent_events: d.recent_events.iter().cloned().collect(),
        }
    }

    /// Subscribe to the real-time event broadcast channel.
    pub fn subscribe(&self) -> broadcast::Receiver<CrewEvent> {
        self.inner.events.subscribe()
    }

    /// List all discovered and built-in skills.
    pub fn list_skills(&self) -> Vec<SkillSummary> {
        self.inner.skills.list()
    }

    /// Shared skill library handle.
    pub fn skill_library(&self) -> Arc<SkillLibrary> {
        self.inner.skills.clone()
    }
}

/// Process-wide shared slot for Bar UI and MCP server to share one orchestrator instance.
pub fn global_slot() -> &'static Mutex<Option<CrewOrchestrator>> {
    static GLOBAL_SLOT: OnceLock<Mutex<Option<CrewOrchestrator>>> = OnceLock::new();
    GLOBAL_SLOT.get_or_init(|| Mutex::new(None))
}

/// Parse and validate a planner-produced task-card JSON array (or `{"tasks": [...]}`).
///
/// Validates unique IDs, existing dependencies, and acyclicity via [`TaskDag::build`].
pub fn parse_task_cards_json(text: &str, default_owner: &str) -> std::result::Result<Vec<CrewTask>, String> {
    let value = extract_first_balanced_json(text)?;
    let arr_val = match value {
        Value::Array(arr) => Value::Array(arr),
        Value::Object(mut obj) => obj
            .remove("tasks")
            .filter(|v| v.is_array())
            .ok_or_else(|| "任务卡 JSON 缺少 tasks 数组".to_owned())?,
        _ => return Err("任务卡 JSON 顶层必须是数组".to_owned()),
    };
    let Value::Array(items) = arr_val else {
        return Err("任务卡 JSON tasks 字段必须是数组".to_owned());
    };
    if items.is_empty() {
        return Err("任务卡数组为空".to_owned());
    }

    let mut raw_items = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let mut obj = item
            .as_object()
            .cloned()
            .ok_or_else(|| format!("第 {} 个任务卡不是 JSON 对象", idx + 1))?;
        let has_id = obj
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_id {
            obj.insert("id".to_owned(), Value::String(format!("task-{}", idx + 1)));
        }
        let has_owner = obj
            .get("owner")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_owner {
            obj.insert("owner".to_owned(), Value::String(default_owner.to_owned()));
        }
        raw_items.push(Value::Object(obj));
    }

    let tasks: Vec<CrewTask> = serde_json::from_value(Value::Array(raw_items))
        .map_err(|e| format!("任务卡字段格式错误：{e}"))?;
    TaskDag::build(tasks.clone()).map_err(|e| format!("任务卡 DAG 校验失败：{e}"))?;
    Ok(tasks)
}

struct BotLease {
    inner: Arc<Inner>,
    bot_id: String,
}

impl BotLease {
    fn new(inner: &Arc<Inner>, bot_id: &str) -> Self {
        inner.inc_bot(bot_id);
        Self {
            inner: inner.clone(),
            bot_id: bot_id.to_owned(),
        }
    }
}

impl Drop for BotLease {
    fn drop(&mut self) {
        self.inner.dec_bot(&self.bot_id);
    }
}

fn finish_run(inner: &Inner) {
    let state = {
        let mut d = inner.lock_data();
        if d.cancel.is_cancelled() || d.state == CrewRunState::Stopped {
            d.state = CrewRunState::Stopped;
        } else if !d.views.is_empty() && d.views.iter().all(|v| v.status == TaskStatus::Done) {
            d.state = CrewRunState::Completed;
        } else {
            d.state = CrewRunState::CompletedWithIssues;
        }
        d.active_bots.clear();
        d.bot_refcount.clear();
        d.state
    };
    inner.locks.release_all();
    inner.emit("run_finished", None, None, format!("Crew 运行结束：{state:?}"));
}

async fn run_coordinator(inner: Arc<Inner>, mut req: CrewStartRequest) {
    if req.tasks.is_empty() {
        match run_planner(&inner, &req.goal).await {
            Ok(Some(tasks)) => {
                inner.emit(
                    "plan_ready",
                    None,
                    Some(inner.config.planner_bot.clone()),
                    format!("Planner 拆解出 {} 张任务卡", tasks.len()),
                );
                req.tasks = tasks;
            }
            Ok(None) => {
                for v in inner.task_views() {
                    if !v.status.is_terminal() {
                        inner.set_task_status(&v.id, TaskStatus::Cancelled);
                    }
                }
                finish_run(&inner);
                return;
            }
            Err(reason) => {
                inner.emit(
                    "planner_fallback",
                    None,
                    Some(inner.config.planner_bot.clone()),
                    format!(
                        "未经 planner 拆解/缺少验收脚本，结果将标记为待补验（原因：{reason}）"
                    ),
                );
                req.tasks = vec![CrewTask::from_goal(&req.goal)];
            }
        }
        {
            let mut d = inner.lock_data();
            d.tasks = req.tasks.clone();
            d.views = req.tasks.iter().map(initial_task_view).collect();
            if d.restatement.is_none() {
                d.restatement = Some(d.goal.chars().take(240).collect());
            }
        }
    }

    let dag = match TaskDag::build(req.tasks.clone()) {
        Ok(dag) => dag,
        Err(e) => {
            inner.emit("error", None, None, format!("任务 DAG 校验失败：{e}"));
            finish_run(&inner);
            return;
        }
    };

    let max_parallel = inner.config.max_parallel_tasks.clamp(1, 8);
    let mut running: JoinSet<String> = JoinSet::new();

    loop {
        if inner.current_cancel_token().is_cancelled() {
            running.abort_all();
            while running.join_next().await.is_some() {}
            inner.locks.release_all();
            for v in inner.task_views() {
                if !v.status.is_terminal() {
                    inner.set_task_status(&v.id, TaskStatus::Cancelled);
                }
            }
            finish_run(&inner);
            return;
        }

        let statuses = inner.snapshot_statuses();
        for task in dag.tasks() {
            let pending_like = !statuses
                .get(&task.id)
                .is_some_and(|s| s.is_terminal());
            if pending_like && let Some(dep) = dag.blocking_dependency(&task.id, &statuses) {
                inner.add_note(
                    &task.id,
                    format!("因前驱任务 `{dep}` 未通过（失败/阻塞/取消）而阻塞"),
                );
                inner.set_task_status(&task.id, TaskStatus::Blocked);
            }
        }

        let statuses = inner.snapshot_statuses();
        for task_id in dag.ready_task_ids(&statuses) {
            if running.len() >= max_parallel {
                break;
            }
            let still_pending = inner
                .snapshot_statuses()
                .get(&task_id)
                .copied()
                .is_some_and(|s| s == TaskStatus::Pending);
            if !still_pending {
                continue;
            }
            let Some(task) = dag.get(&task_id).cloned() else {
                continue;
            };
            if !inner.locks.try_acquire(&task_id, &task.write_scope) {
                continue;
            }
            inner.set_task_status(&task_id, TaskStatus::Running);
            inner.emit(
                "task_dispatch",
                Some(task_id.clone()),
                Some(task.owner.clone()),
                format!("派发任务：{}", task.title),
            );
            let inner_clone = inner.clone();
            running.spawn(async move {
                run_task_pipeline(&inner_clone, &task).await;
                task.id
            });
        }

        if running.is_empty() && inner.all_tasks_terminal() {
            break;
        }

        let cancel = inner.current_cancel_token();
        tokio::select! {
            _ = cancel.cancelled() => {}
            joined = running.join_next(), if !running.is_empty() => {
                if let Some(Err(err)) = joined
                    && err.is_panic()
                {
                    inner.emit("error", None, None, "后台任务线程异常退出（已忽略并继续清理）");
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
    }

    finish_run(&inner);
}

async fn run_planner(inner: &Arc<Inner>, goal: &str) -> std::result::Result<Option<Vec<CrewTask>>, String> {
    let Some(planner) = inner
        .roster
        .iter()
        .find(|b| b.id == inner.config.planner_bot && b.enabled)
        .cloned()
    else {
        return Err(format!(
            "未配置可用的 planner 机器人 `{}`",
            inner.config.planner_bot
        ));
    };

    let _lease = BotLease::new(inner, &planner.id);
    let plan_task = CrewTask {
        id: "__planner__".to_owned(),
        title: "目标拆解规划".to_owned(),
        goal: goal.to_owned(),
        write_scope: Vec::new(),
        requirements: vec!["只读分析，输出任务卡 JSON 数组".to_owned()],
        acceptance: Vec::new(),
        boundaries: vec!["禁止修改任何文件".to_owned()],
        depends_on: Vec::new(),
        owner: planner.id.clone(),
    };
    let skill_bundle = inner.skills.skill_prompt_bundle(&planner.skill_ids, goal, 16_000);
    let initial_prompt = format!(
        "用户目标：{goal}\n\n\
        请先用自己的话复述用户目标与最小改动范围，并明确核心数据形状与不变量，再把目标拆解为工程任务卡 JSON 数组。\n\
        只输出 JSON 数组（不要多余寒暄），每项字段：\n\
        - id（字符串，唯一）、title、goal、owner（默认 builder）\n\
        - write_scope：相对工作区的可写路径前缀数组（纯只读任务用 []）\n\
        - requirements：要求字符串数组\n\
        - acceptance：验收脚本数组，每项 {{\"name\":\"...\",\"command\":\"...\",\"timeout_secs\":120}}，必须是本机真实可执行的命令（如 cargo test / pytest / 脚本检查），没有把握时用空数组 []\n\
        - boundaries：边界约束字符串数组、depends_on：前驱任务 id 数组\n\
        并发任务的 write_scope 不得重叠。"
    );

    let ctx = BotRunContext {
        bot: planner,
        task: plan_task,
        workspace: inner.config.workspace.clone(),
        mode: inner.config.mode,
        base_llm: inner.base_llm.clone(),
        skill_bundle,
        initial_prompt,
        max_turns: inner.config.max_bot_turns,
        command_timeout_secs: inner.config.command_timeout_secs,
        skill_library: inner.skills.clone(),
        locks: inner.locks.clone(),
    };

    let cancel = inner.current_cancel_token();
    let run_fut = inner.runner.run_turn(ctx, inner.clone() as Arc<dyn CrewRuntimeHandle>);
    tokio::pin!(run_fut);
    let res = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        r = &mut run_fut => r,
    };

    let report = res.map_err(|e| redact_secret(&e.to_string(), Some(&inner.base_llm.api_key)))?;
    if report.stopped || cancel.is_cancelled() {
        return Ok(None);
    }

    {
        let mut d = inner.lock_data();
        if d.restatement.is_none() {
            if let Some(rs) = report.restatement.filter(|s| !s.trim().is_empty()) {
                d.restatement = Some(rs);
            } else {
                let s = report.summary.trim();
                if !s.is_empty() && !s.starts_with('{') && !s.starts_with('[') {
                    d.restatement = Some(s.chars().take(240).collect());
                }
            }
        }
    }

    parse_task_cards_json(&report.summary, "builder")
        .map(Some)
        .map_err(|e| format!("planner 输出无法解析为合法任务卡：{e}"))
}

fn resolve_bot(inner: &Inner, preferred_id: &str) -> BotSpec {
    inner
        .roster
        .iter()
        .find(|b| b.id == preferred_id && b.enabled)
        .or_else(|| inner.roster.iter().find(|b| b.id == "builder" && b.enabled))
        .or_else(|| inner.roster.iter().find(|b| b.enabled))
        .cloned()
        .unwrap_or_default()
}

async fn run_task_pipeline(inner: &Arc<Inner>, task: &CrewTask) {
    let _task_guard = TaskRuntimeGuard {
        inner: inner.clone(),
        task_id: task.id.clone(),
        bot_ids: Vec::new(),
    };

    inner
        .lock_data()
        .active_write_scopes
        .insert(task.id.clone(), task.write_scope.clone());

    let max_attempts = inner.config.max_retries_per_task.saturating_add(1);
    let mut feedback: Vec<String> = Vec::new();
    // Baseline captured once per task so files written out-of-scope in an earlier attempt
    // remain flagged until the builder actually reverts them.
    let baseline = snapshot_workspace(inner.config.workspace.clone()).await;

    for attempt in 1..=max_attempts {
        if !inner.wait_if_paused_async().await {
            inner.set_task_status(&task.id, TaskStatus::Cancelled);
            return;
        }

        inner.set_view(&task.id, |v| {
            v.attempt = attempt;
            v.status = TaskStatus::Running;
        });

        let bot = resolve_bot(inner, &task.owner);

        let skill_bundle = inner.skills.skill_prompt_bundle(
            &bot.skill_ids,
            &format!("{} {} {}", task.title, task.goal, task.requirements.join(" ")),
            16_000,
        );

        let task_json = serde_json::to_string_pretty(task).unwrap_or_else(|_| task.goal.clone());
        let mut prompt = format!(
            "请执行以下工程任务卡。首句先用自己的话复述目标与最小改动范围。\n\
             严格只修改 write_scope 内的文件（空数组表示纯只读，禁止写任何文件），完成后调用 finish 汇报变更摘要。\n\
             任务卡 JSON：\n{task_json}\n\n\
             边界约束：{}\n要求清单：{}\n",
            task.boundaries.join("；"),
            task.requirements.join("；")
        );
        if !feedback.is_empty() {
            prompt.push_str("\n## 上一轮失败/纠偏反馈（必须处理）\n");
            prompt.push_str(&feedback.join("\n"));
            prompt.push('\n');
        }
        {
            let d = inner.lock_data();
            if !d.steering_log.is_empty() {
                prompt.push_str("\n## 最近的用户实时纠偏方向（最新优先）\n");
                for msg in d.steering_log.iter().rev().take(10) {
                    prompt.push_str(&format!("- {msg}\n"));
                }
            }
        }

        let ctx = BotRunContext {
            bot: bot.clone(),
            task: task.clone(),
            workspace: inner.config.workspace.clone(),
            mode: inner.config.mode,
            base_llm: inner.base_llm.clone(),
            skill_bundle,
            initial_prompt: prompt,
            max_turns: inner.config.max_bot_turns,
            command_timeout_secs: inner.config.command_timeout_secs,
            skill_library: inner.skills.clone(),
            locks: inner.locks.clone(),
        };

        let _bot_lease = BotLease::new(inner, &bot.id);
        let cancel = inner.current_cancel_token();
        let run_fut = inner
            .runner
            .run_turn(ctx, inner.clone() as Arc<dyn CrewRuntimeHandle>);
        tokio::pin!(run_fut);
        let report_res = tokio::select! {
            _ = cancel.cancelled() => None,
            r = &mut run_fut => Some(r),
        };
        drop(_bot_lease);

        let Some(report_res) = report_res else {
            inner.set_task_status(&task.id, TaskStatus::Cancelled);
            return;
        };

        let report = match report_res {
            Ok(r) => r,
            Err(e) => {
                let msg = redact_secret(&e.to_string(), Some(&inner.base_llm.api_key));
                inner.add_note(&task.id, format!("第 {attempt} 轮执行错误：{msg}"));
                feedback = vec![format!("builder 上一轮执行报错：{msg}")];
                if attempt < max_attempts {
                    continue;
                }
                inner.set_view(&task.id, |v| v.last_verdict = Some(Verdict::Fail));
                inner.set_task_status(&task.id, TaskStatus::Failed);
                return;
            }
        };

        {
            let mut d = inner.lock_data();
            if d.restatement.is_none() {
                d.restatement = report
                    .restatement
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        let s = report.summary.trim();
                        (!s.is_empty()).then(|| s.chars().take(240).collect())
                    });
            }
        }

        if report.stopped || cancel.is_cancelled() {
            inner.set_task_status(&task.id, TaskStatus::Cancelled);
            return;
        }
        if report.budget_exhausted {
            inner.add_note(&task.id, report.summary.clone());
            inner.set_view(&task.id, |v| v.last_verdict = Some(Verdict::Blocked));
            inner.set_task_status(&task.id, TaskStatus::Blocked);
            return;
        }

        let after = snapshot_workspace(inner.config.workspace.clone()).await;
        let changed_files = diff_snapshots(&baseline, &after);

        // 4. Out-of-scope hash check performed by the orchestrator itself.
        let scope_union = inner.active_scope_union();
        let out_of_scope: Vec<String> = changed_files
            .iter()
            .filter(|rel| !path_in_scope(Path::new(rel.as_str()), &scope_union))
            .cloned()
            .collect();

        if !out_of_scope.is_empty() {
            let msg = format!(
                "检测到 write_scope 之外的文件变更（{} 个）：{}",
                out_of_scope.len(),
                out_of_scope.join(", ")
            );
            inner.add_note(&task.id, msg.clone());
            inner.set_view(&task.id, |v| v.last_verdict = Some(Verdict::Fail));
            feedback = vec![
                format!("{msg}。严禁越界写文件，请将修改限制在 write_scope 内（编排器不会自动删除或回滚文件）。"),
            ];
            if attempt < max_attempts {
                continue;
            }
            inner.set_task_status(&task.id, TaskStatus::Failed);
            return;
        }

        // 5. Scripted acceptance gates executed by the orchestrator itself.
        inner.set_task_status(&task.id, TaskStatus::Verifying);
        if task.acceptance.is_empty() {
            inner.set_view(&task.id, |v| {
                v.last_verdict = Some(Verdict::NotVerified);
            });
            inner.add_note(
                &task.id,
                "缺少 acceptance 验收脚本，无法进行脚本验证，最高只能判待补验（Unverified）",
            );
            inner.set_task_status(&task.id, TaskStatus::Unverified);
            return;
        }

        let mut records = Vec::new();
        let mut stopped_midway = false;
        for spec in &task.acceptance {
            if !inner.wait_if_paused_async().await {
                stopped_midway = true;
                break;
            }
            let vr = run_acceptance(
                &inner.config.workspace,
                spec,
                inner.config.command_timeout_secs,
                &cancel,
            )
            .await;
            inner.emit(
                "verdict",
                Some(task.id.clone()),
                None,
                format!(
                    "验收 `{}`（{}）：{}（{}）",
                    vr.name,
                    vr.command,
                    vr.verdict.label_zh(),
                    vr.reason
                ),
            );
            records.push(vr);
        }
        if stopped_midway || cancel.is_cancelled() {
            inner.set_task_status(&task.id, TaskStatus::Cancelled);
            return;
        }

        let all_pass = records.iter().all(|r| r.verdict == Verdict::Pass);
        let any_fail = records.iter().any(|r| r.verdict == Verdict::Fail);
        let any_blocked = records.iter().any(|r| r.verdict == Verdict::Blocked);
        let last_verdict = if all_pass {
            Verdict::Pass
        } else if any_fail {
            Verdict::Fail
        } else if any_blocked {
            Verdict::Blocked
        } else {
            Verdict::NotVerified
        };
        inner.set_view(&task.id, |v| {
            v.last_verdict = Some(last_verdict);
            v.verdicts = records.clone();
        });

        if !all_pass {
            if last_verdict == Verdict::NotVerified {
                inner.add_note(
                    &task.id,
                    "存在验收项返回待补验（如 0 条测试用例通过），不能视为通过",
                );
            }
            feedback = records
                .iter()
                .filter(|r| r.verdict != Verdict::Pass)
                .map(|r| {
                    format!(
                        "- 验收 `{}` 命令 `{}` 未通过：{}；输出摘录：{}",
                        r.name, r.command, r.reason, r.evidence_excerpt
                    )
                })
                .collect();
            if attempt < max_attempts {
                continue;
            }
            let final_status = if any_fail {
                TaskStatus::Failed
            } else if any_blocked {
                TaskStatus::Blocked
            } else {
                TaskStatus::Unverified
            };
            inner.set_task_status(&task.id, final_status);
            return;
        }

        // 6. Independent reviewer in a fresh conversation context.
        if inner.config.require_review {
            let Some(reviewer) = inner
                .roster
                .iter()
                .find(|b| b.id == "reviewer" && b.enabled)
                .cloned()
            else {
                inner.set_view(&task.id, |v| v.last_verdict = Some(Verdict::NotVerified));
                inner.add_note(&task.id, "require_review 已开启但未配置可用 reviewer，独立审查未完成");
                inner.set_task_status(&task.id, TaskStatus::Unverified);
                return;
            };

            inner.set_task_status(&task.id, TaskStatus::Reviewing);
            let _rev_lease = BotLease::new(inner, &reviewer.id);
            let mut review_task = task.clone();
            review_task.write_scope = Vec::new();
            review_task.owner = reviewer.id.clone();
            let review_skill_bundle = inner.skills.skill_prompt_bundle(
                &reviewer.skill_ids,
                &format!("审查 {}", task.title),
                12_000,
            );
            let evidence_json = serde_json::to_string_pretty(&records).unwrap_or_default();
            let review_prompt = format!(
                "你是独立代码审查员（全新对话上下文，不继承 builder 历史，绝不盲信开发自述）。\n\
                 请只读审查实际代码变更（可用 read_file / grep_files / run_command 检查），重点找逻辑 bug、越界改动、被删改或弱化的测试、未满足需求。不要跑会修改文件的命令。\n\
                 完成后直接调用 finish，并在 finish 的参数顶层直接给出三个字段：\"approve\"（布尔 true/false）、\"issues\"（字符串数组，无问题给 []）、\"summary\"（简短中文总结，纯文本即可，不要塞 JSON 字符串）。\n\n\
                 任务卡：\n{}\n\n本轮磁盘变更文件：{:?}\nbuilder 自述摘要：{}\n编排器脚本验收证据：\n{}",
                serde_json::to_string_pretty(task).unwrap_or_default(),
                changed_files,
                report.summary.chars().take(600).collect::<String>(),
                evidence_json
            );
            let review_ctx = BotRunContext {
                bot: reviewer,
                task: review_task,
                workspace: inner.config.workspace.clone(),
                mode: inner.config.mode,
                base_llm: inner.base_llm.clone(),
                skill_bundle: review_skill_bundle,
                initial_prompt: review_prompt,
                max_turns: inner.config.max_bot_turns,
                command_timeout_secs: inner.config.command_timeout_secs,
                skill_library: inner.skills.clone(),
                locks: inner.locks.clone(),
            };
            let review_fut = inner.runner.run_turn(
                review_ctx,
                inner.clone() as Arc<dyn CrewRuntimeHandle>,
            );
            tokio::pin!(review_fut);
            let review_res = tokio::select! {
                _ = cancel.cancelled() => None,
                r = &mut review_fut => Some(r),
            };
            drop(_rev_lease);

            let Some(review_res) = review_res else {
                inner.set_task_status(&task.id, TaskStatus::Cancelled);
                return;
            };
            if cancel.is_cancelled() {
                inner.set_task_status(&task.id, TaskStatus::Cancelled);
                return;
            }

            let parsed_review = review_res
                .map_err(|e| e.to_string())
                .and_then(|r| parse_reviewer_verdict(&r.summary));

            match parsed_review {
                Ok((true, _issues, summary)) => {
                    inner.add_note(&task.id, format!("独立审查通过：{summary}"));
                    inner.set_task_status(&task.id, TaskStatus::Done);
                    return;
                }
                Ok((false, issues, summary)) => {
                    let issue_msg = if issues.is_empty() {
                        summary.clone()
                    } else {
                        issues.join("；")
                    };
                    inner.add_note(
                        &task.id,
                        format!("独立审查未通过（第 {attempt} 轮）：{issue_msg}"),
                    );
                    inner.set_view(&task.id, |v| v.last_verdict = Some(Verdict::Fail));
                    feedback = vec![format!(
                        "独立 reviewer 审查未批准，必须修复以下问题：{issue_msg}"
                    )];
                    if attempt < max_attempts {
                        continue;
                    }
                    inner.set_task_status(&task.id, TaskStatus::Failed);
                    return;
                }
                Err(err) => {
                    inner.set_view(&task.id, |v| v.last_verdict = Some(Verdict::NotVerified));
                    inner.add_note(
                        &task.id,
                        format!("独立审查未完成（reviewer 报错或未输出合法 approve JSON）：{err}"),
                    );
                    inner.set_task_status(&task.id, TaskStatus::Unverified);
                    return;
                }
            }
        }

        inner.set_task_status(&task.id, TaskStatus::Done);
        return;
    }

    inner.set_task_status(&task.id, TaskStatus::Failed);
}

fn parse_reviewer_verdict(summary: &str) -> std::result::Result<(bool, Vec<String>, String), String> {
    let val = extract_first_balanced_json(summary)?;
    let obj = val
        .as_object()
        .ok_or_else(|| "reviewer 输出顶层不是 JSON 对象".to_owned())?;
    let approve = obj
        .get("approve")
        .and_then(Value::as_bool)
        .ok_or_else(|| "reviewer JSON 缺少布尔字段 approve".to_owned())?;
    let issues = obj
        .get("issues")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok((approve, issues, summary))
}

fn snapshot_workspace_sync(root: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 12 || out.len() >= MAX_SNAPSHOT_FILES {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if out.len() >= MAX_SNAPSHOT_FILES {
                break;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if !SNAPSHOT_SKIP_DIRS.contains(&name_str.as_ref()) {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() {
                if is_snapshot_noise_file(&name_str) {
                    continue;
                }
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                let Ok(norm) = normalize_rel_path(rel) else {
                    continue;
                };
                if let Ok(bytes) = fs::read(&path) {
                    let mut hasher = Sha256::new();
                    hasher.update(&bytes);
                    out.insert(norm, format!("{:x}", hasher.finalize()));
                }
            }
        }
    }
    out
}

async fn snapshot_workspace(root: PathBuf) -> HashMap<String, String> {
    tokio::task::spawn_blocking(move || snapshot_workspace_sync(&root))
        .await
        .unwrap_or_default()
}

fn diff_snapshots(
    before: &HashMap<String, String>,
    after: &HashMap<String, String>,
) -> Vec<String> {
    let mut changed = std::collections::BTreeSet::new();
    for (k, v) in after {
        if before.get(k) != Some(v) {
            changed.insert(k.clone());
        }
    }
    for k in before.keys() {
        if !after.contains_key(k) {
            changed.insert(k.clone());
        }
    }
    changed.into_iter().collect()
}


#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn tool_cache_artifacts_are_excluded_from_scope_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("__pycache__")).unwrap();
        fs::create_dir_all(root.join(".pytest_cache")).unwrap();
        fs::write(root.join("src/a.py"), b"x = 1").unwrap();
        fs::write(root.join("notes.txt"), b"keep me").unwrap();

        let before = snapshot_workspace_sync(root);

        // Running Python tests generates bytecode/cache outside the task write_scope.
        fs::write(root.join("__pycache__/a.cpython-312.pyc"), b"\x00bytecode").unwrap();
        fs::create_dir_all(root.join("src/__pycache__")).unwrap();
        fs::write(root.join("src/__pycache__/extra.pyc"), b"pyc").unwrap();
        fs::write(root.join(".pytest_cache/lastfailed"), b"{}").unwrap();
        fs::write(root.join(".coverage"), b"data").unwrap();
        fs::write(root.join("stray.tmp"), b"should be detected").unwrap();

        let after = snapshot_workspace_sync(root);
        let changed = diff_snapshots(&before, &after);

        assert_eq!(
            changed,
            vec!["stray.tmp".to_owned()],
            "only real source/file changes must appear in scope diff, got {changed:?}"
        );
    }
}
