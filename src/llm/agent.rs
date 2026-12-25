//! Native multi-LLM visual agent session runtime built on top of `crate::session::Session`.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::{
        Backend, Capture,
        win_hooks::{GlobalEscStop, PhysicalInputMonitor},
        win_uia,
    },
    frame::{FrameEncoding, VideoFrame},
    history::{TaskOutcome, TaskRecord, now_unix_secs},
    ink::Tone,
    llm::{
        client::{LlmClient, LlmMessage, LlmUsage},
        config::{AgentMode, LlmConfig, is_loopback_url, redact_secret},
        instant,
        live::{ActionResolveResult, BatchExecResult, BoxFuture, LiveHost, run_live_goal},
        prompt::{
            AgentAction, AgentTurn, append_task_memory_context, build_system_prompt, make_ink_text,
            parse_agent_turn, resolve_uia_element_action, translate_action,
        },
        safety::{build_dry_run_preview, check_dangerous_with_options, is_acting_command},
        stream::{
            ActionMarker, FrameDiffDetector, LiveFrameBuffer, markers_from_commands,
            prepare_video_frame_with_privacy_async,
        },
    },
    options::{Mode, Options},
    protocol::{Screen, Trace},
    session::{
        self, ConnectionState, ControlCommand, Incoming, Packet, SessionEvent,
        run_control::AgentRunControl,
    },
};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const LIVE_FRAME_MAX_AGE: Duration = Duration::from_secs(3);
const LIVE_FRAME_WAIT_STEP: Duration = Duration::from_millis(1200);
const LIVE_FRAME_STALL_WAIT: Duration = Duration::from_secs(10);
const POST_ACTION_FRAME_SYNC_TIMEOUT: Duration = Duration::from_millis(350);
const COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_HISTORY_MESSAGES: usize = 12;
const MAX_ASSISTANT_HISTORY_CHARS: usize = 2000;
const MAX_GOAL_MEMORY_APPS: usize = 8;
const MAX_GOAL_MEMORY_LESSONS: usize = 4;
const UIA_MAX_ELEMENTS: usize = 80;
const MAX_STALE_ACTING_STREAK: u32 = 5;
const MAX_CONSECUTIVE_PARSE_FAILURES: u32 = 2;
const SENSITIVE_APP_PAUSE_NOTICE: &str =
    "检测到敏感密码/安全应用，已暂停截屏上传，请切回普通窗口后继续";

/// Run a standalone CLI / interactive multi-LLM visual agent session.
pub async fn run(opts: &Options, mut backend: Backend, trace: Trace) -> Result<()> {
    let limit = opts.limit();
    let deadline = limit.map(|d| tokio::time::Instant::now() + d);

    if opts.mode != Mode::Sandbox {
        let check = async {
            match deadline {
                Some(dl) => {
                    tokio::time::timeout_at(dl, backend.capture.frame(FrameEncoding::NativeRaw))
                        .await
                        .context("Timed out checking screen capture")?
                        .context("Cannot capture the screen before connecting")
                }
                None => backend
                    .capture
                    .frame(FrameEncoding::NativeRaw)
                    .await
                    .context("Cannot capture the screen before connecting"),
            }
        };
        tokio::select! {
            signal = crate::interrupt() => {
                let _ = backend.reset().await;
                return signal;
            }
            frame = check => {
                if let Err(e) = frame {
                    let _ = backend.reset().await;
                    return Err(e);
                }
            }
        }
    }

    let llm_cfg = opts.llm_config();
    let llm_client = match LlmClient::new(llm_cfg.clone()) {
        Ok(c) => c,
        Err(e) => {
            let _ = backend.reset().await;
            return Err(e);
        }
    };

    let (session, events, peer) = session::pair_for_custom_llm(opts, &trace, &backend.capture);
    let capture = backend.capture.clone();
    let screen = backend.screen;
    let stay_connected = opts.interactive || opts.bar || opts.ui;

    let mut driver = AgentDriver::new(
        opts,
        llm_cfg,
        llm_client,
        capture,
        screen,
        stay_connected,
        None,
    );
    driver.set_run_control(session.run_control());

    let exchange = async {
        tokio::select! {
            res = session.run(&mut backend, events) => res,
            res = driver.run(peer) => res,
        }
    };

    let result = match deadline {
        Some(dl) => {
            tokio::select! {
                res = exchange => res,
                signal = crate::interrupt() => signal,
                _ = tokio::time::sleep_until(dl) => {
                    println!("[TIMEOUT] Reached {}s", limit.unwrap_or_default().as_secs_f64());
                    Ok(())
                }
            }
        }
        None => {
            tokio::select! {
                res = exchange => res,
                signal = crate::interrupt() => signal,
            }
        }
    };

    trace.record("end", &json!({ "transport": "llm" }));
    let reset = backend.reset().await;
    if let Err(e) = &result
        && reset.is_err()
    {
        eprintln!("[LLM SESSION] {e:#}");
    }
    reset?;
    result
}

/// Run the multi-LLM visual agent session under external UI (`bar.rs`) control.
pub async fn run_controlled(
    opts: &Options,
    mut backend: Backend,
    trace: Trace,
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let _ = observer.send(SessionEvent::State(ConnectionState::Connecting));
    let limit = opts.limit();
    let deadline = limit.map(|d| tokio::time::Instant::now() + d);

    if opts.mode != Mode::Sandbox {
        let capture_check = async {
            match deadline {
                Some(dl) => {
                    tokio::time::timeout_at(dl, backend.capture.frame(FrameEncoding::NativeRaw))
                        .await
                        .context("Timed out checking screen capture")?
                        .context("Cannot capture the screen before connecting")
                }
                None => backend
                    .capture
                    .frame(FrameEncoding::NativeRaw)
                    .await
                    .context("Cannot capture the screen before connecting"),
            }
        };
        let checked = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let reset = backend.reset().await;
                if let Err(e) = &reset {
                    let _ = observer.send(SessionEvent::Log(format!("Reset error: {e:#}")));
                }
                let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
                return reset;
            }
            frame = capture_check => frame,
        };
        if let Err(e) = checked {
            let reset = backend.reset().await;
            let _ = observer.send(SessionEvent::Log(format!("Capture error: {e:#}")));
            if let Err(reset_err) = &reset {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
            let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
            reset?;
            return Err(e);
        }
    }

    let llm_cfg = opts.llm_config();
    let llm_client = match LlmClient::new(llm_cfg.clone()) {
        Ok(c) => c,
        Err(e) => {
            let reset = backend.reset().await;
            let _ = observer.send(SessionEvent::Log(format!("LLM configuration error: {e:#}")));
            let _ = observer.send(SessionEvent::Status {
                text: e.to_string(),
                tone: Tone::Error,
            });
            if let Err(reset_err) = &reset {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
            let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
            reset?;
            return Err(e);
        }
    };

    let (session, events, peer) = session::pair_for_custom_llm(opts, &trace, &backend.capture);
    let session = session.with_observer(observer.clone());
    let capture = backend.capture.clone();
    let screen = backend.screen;

    // One shared run-control state machine across Session (per-command gate) and AgentDriver
    // (steer keywords, model-step pause gate, cancellation).
    let run_control = Arc::new(AgentRunControl::new(
        llm_cfg.physical_input_priority,
        llm_cfg.action_speed,
        cancel.clone(),
    ));
    let mut session = session;
    session.set_run_control(run_control.clone());

    let mut driver = AgentDriver::new(
        opts,
        llm_cfg.clone(),
        llm_client,
        capture,
        screen,
        true,
        Some(observer.clone()),
    );
    driver.set_run_control(run_control.clone());
    driver.set_cancel_token(cancel.clone());

    // Physical input priority: monitor non-injected keyboard/mouse hooks and forward activity
    // transitions into `run_control`. The guard lives until `run_controlled` returns (Drop unhooks
    // and joins the monitor thread). Hook startup failure never blocks the session.
    let mut _input_monitor_guard = None;
    if llm_cfg.physical_input_priority {
        match PhysicalInputMonitor::start(Duration::from_millis(700)) {
            Ok((guard, mut monitor_rx)) => {
                _input_monitor_guard = Some(guard);
                let rc_forward = run_control.clone();
                let cancel_forward = cancel.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            biased;
                            _ = cancel_forward.cancelled() => break,
                            changed = monitor_rx.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                                let active = *monitor_rx.borrow_and_update();
                                rc_forward.set_user_active(active);
                            }
                        }
                    }
                });
            }
            Err(err) => {
                let _ = observer.send(SessionEvent::Log(format!(
                    "物理键鼠优先监听不可用，已回退为仅手动暂停控制: {err:#}"
                )));
            }
        }
    }

    let exchange = async {
        tokio::select! {
            res = session.run_with_control(&mut backend, events, Some(control)) => res,
            res = driver.run(peer) => res,
        }
    };

    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(()),
        res = exchange => res,
        _ = async {
            match deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending().await,
            }
        } => {
            let _ = observer.send(SessionEvent::Log("Session timeout reached".into()));
            Ok(())
        }
    };

    trace.record("end", &json!({ "transport": "llm" }));
    let reset = backend.reset().await;
    if let Err(e) = &result {
        let secret = opts.llm_config().resolve_api_key();
        let clean = redact_secret(&format!("{e:#}"), secret.as_deref());
        let _ = observer.send(SessionEvent::Log(format!("LLM session error: {clean}")));
    }
    if let Err(e) = &reset {
        let _ = observer.send(SessionEvent::Log(format!("Reset error: {e:#}")));
    }
    let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
    reset?;
    result
}

#[derive(Clone, Debug, Default)]
struct GoalStats {
    steps: u32,
    input_tokens: u64,
    output_tokens: u64,
    estimated_cost_usd: f64,
    summary: String,
    stopped_early: bool,
    privacy_paused: bool,
    observed_apps: Vec<String>,
    lessons: Vec<String>,
}

fn update_goal_stats(stats: &Arc<Mutex<GoalStats>>, f: impl FnOnce(&mut GoalStats)) {
    if let Ok(mut guard) = stats.lock() {
        f(&mut guard);
    }
}

fn record_observed_app(stats: &Arc<Mutex<GoalStats>>, process_name: &str) {
    let trimmed = process_name.trim();
    if trimmed.is_empty()
        || crate::task_memory::is_sensitive_app_name(trimmed)
        || crate::policy::is_extra_sensitive_process(trimmed)
    {
        return;
    }
    update_goal_stats(stats, |s| {
        if s.observed_apps.len() >= MAX_GOAL_MEMORY_APPS {
            return;
        }
        if !s
            .observed_apps
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            s.observed_apps.push(trimmed.to_owned());
        }
    });
}

fn record_goal_lesson(stats: &Arc<Mutex<GoalStats>>, lesson: impl Into<String>) {
    let raw = lesson.into();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    update_goal_stats(stats, |s| {
        if s.lessons.len() >= MAX_GOAL_MEMORY_LESSONS {
            return;
        }
        if !s
            .lessons
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            s.lessons.push(trimmed.to_owned());
        }
    });
}

fn compose_effective_context(
    base_context: &str,
    dynamic_extra: &str,
    memory_block: Option<&str>,
) -> String {
    let base = base_context.trim();
    let extra = dynamic_extra.trim();
    let combined = if extra.is_empty() {
        base.to_owned()
    } else if base.is_empty() {
        extra.to_owned()
    } else {
        format!("{base}\n\n{extra}")
    };
    append_task_memory_context(&combined, memory_block)
}

fn build_task_record(
    goal: &str,
    llm_cfg: &LlmConfig,
    outcome: TaskOutcome,
    stats: &GoalStats,
    duration_ms: u64,
    summary_override: Option<&str>,
    fallback_summary: &str,
) -> TaskRecord {
    let model = {
        let m = llm_cfg.model.trim();
        if m.is_empty() {
            llm_cfg.display_label()
        } else {
            m.to_owned()
        }
    };
    let mode = if llm_cfg.realtime_game_mode {
        "Game".to_owned()
    } else if llm_cfg.is_live_stream() {
        "Live".to_owned()
    } else {
        llm_cfg.agent_mode.short_label().to_owned()
    };
    let summary = match summary_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => text.to_owned(),
        None if !stats.summary.trim().is_empty() => stats.summary.clone(),
        None => fallback_summary.to_owned(),
    };
    TaskRecord {
        timestamp_unix: now_unix_secs(),
        goal: goal.to_owned(),
        model,
        mode,
        outcome,
        steps: stats.steps,
        input_tokens: stats.input_tokens,
        output_tokens: stats.output_tokens,
        estimated_cost_usd: stats.estimated_cost_usd,
        duration_ms,
        summary,
    }
}

#[cfg(not(test))]
fn persist_task_history(record: TaskRecord) {
    crate::history::record_task(record);
}

#[cfg(test)]
fn persist_task_history(_record: TaskRecord) {
    // Skip writing to the real user state directory during unit/integration tests.
}

fn build_goal_memory_entry(
    task_memory_enabled: bool,
    goal: &str,
    llm_cfg: &LlmConfig,
    outcome: TaskOutcome,
    stats: &GoalStats,
    summary_override: Option<&str>,
    fallback_summary: &str,
) -> Option<crate::task_memory::MemoryEntry> {
    if !task_memory_enabled || stats.privacy_paused {
        return None;
    }
    if stats
        .observed_apps
        .iter()
        .any(|app| crate::task_memory::is_sensitive_app_name(app))
    {
        return None;
    }
    let model = {
        let m = llm_cfg.model.trim();
        if m.is_empty() {
            llm_cfg.display_label()
        } else {
            m.to_owned()
        }
    };
    let mode = if llm_cfg.realtime_game_mode {
        "Game".to_owned()
    } else if llm_cfg.is_live_stream() {
        "Live".to_owned()
    } else {
        llm_cfg.agent_mode.short_label().to_owned()
    };
    let outcome_str = match outcome {
        TaskOutcome::Completed => "completed",
        TaskOutcome::Stopped => "stopped",
        TaskOutcome::Failed => "failed",
    };
    let summary = match summary_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => text.to_owned(),
        None if !stats.summary.trim().is_empty() => stats.summary.clone(),
        None => fallback_summary.to_owned(),
    };
    Some(crate::task_memory::MemoryEntry {
        id: String::new(),
        timestamp_unix: now_unix_secs(),
        mode,
        model,
        goal: goal.to_owned(),
        outcome: outcome_str.to_owned(),
        steps: stats.steps,
        summary,
        apps: stats.observed_apps.clone(),
        lessons: stats.lessons.clone(),
    })
}

#[cfg(not(test))]
fn persist_task_memory(entry: crate::task_memory::MemoryEntry) {
    crate::task_memory::record_entry(entry);
}

#[cfg(test)]
fn persist_task_memory(_entry: crate::task_memory::MemoryEntry) {
    // Skip writing to the real user state directory during unit/integration tests.
}

#[allow(clippy::too_many_arguments)]
fn record_goal_memory(
    task_memory_enabled: bool,
    goal: &str,
    llm_cfg: &LlmConfig,
    outcome: TaskOutcome,
    stats: &GoalStats,
    summary_override: Option<&str>,
    fallback_summary: &str,
) {
    if let Some(entry) = build_goal_memory_entry(
        task_memory_enabled,
        goal,
        llm_cfg,
        outcome,
        stats,
        summary_override,
        fallback_summary,
    ) {
        persist_task_memory(entry);
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn record_goal_memory_to_path(
    path: &std::path::Path,
    task_memory_enabled: bool,
    goal: &str,
    llm_cfg: &LlmConfig,
    outcome: TaskOutcome,
    stats: &GoalStats,
    summary_override: Option<&str>,
    fallback_summary: &str,
) -> Result<bool> {
    let Some(entry) = build_goal_memory_entry(
        task_memory_enabled,
        goal,
        llm_cfg,
        outcome,
        stats,
        summary_override,
        fallback_summary,
    ) else {
        return Ok(false);
    };
    crate::task_memory::record_entry_to_path(path, entry)?;
    Ok(true)
}

async fn acquire_fresh_frame_with<F, Fut, OnStall, StallFut>(
    frame_buffer: &LiveFrameBuffer,
    max_age: Duration,
    wait_step: Duration,
    stall_budget: Duration,
    mut fallback_capture: F,
    on_stall: OnStall,
) -> Result<(Option<u64>, VideoFrame)>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<VideoFrame>>,
    OnStall: FnOnce(Option<Duration>) -> StallFut,
    StallFut: std::future::Future<Output = ()>,
{
    if let Some((seq, frame)) = frame_buffer.latest_fresh(max_age) {
        return Ok((Some(seq), frame));
    }

    let deadline = tokio::time::Instant::now() + stall_budget;
    let mut on_stall = Some(on_stall);
    let mut attempt: u32 = 0;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if let Some((seq, frame)) = frame_buffer
            .wait_fresh(max_age, wait_step.min(remaining))
            .await
        {
            return Ok((Some(seq), frame));
        }

        if let Some(cb) = on_stall.take() {
            cb(frame_buffer.last_captured_age()).await;
        }

        match fallback_capture().await {
            Ok(frame) => return Ok((None, frame)),
            Err(err) => {
                attempt = attempt.saturating_add(1);
                let remaining_after =
                    deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining_after.is_zero() {
                    return Err(err).with_context(|| {
                        format!(
                            "Timed out waiting {}s for a fresh screen frame (last frame age: {:?})",
                            stall_budget.as_secs(),
                            frame_buffer.last_captured_age()
                        )
                    });
                }
                let backoff =
                    Duration::from_millis((200u64.saturating_mul(u64::from(attempt))).min(1000))
                        .min(remaining_after);
                if let Some((seq, frame)) = frame_buffer.wait_fresh(max_age, backoff).await {
                    return Ok((Some(seq), frame));
                }
            }
        }
    }
}

struct AgentDriver {
    mode: Mode,
    llm_cfg: LlmConfig,
    llm_client: LlmClient,
    grounder_client: Option<LlmClient>,
    capture: Capture,
    screen: Screen,
    stay_connected: bool,
    task_memory_enabled: bool,
    initial_prompt: Option<String>,
    base_context: String,
    actions_summary: Option<String>,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
    run_control: Arc<AgentRunControl>,
    cancel: CancellationToken,
}

impl AgentDriver {
    #[allow(clippy::too_many_arguments)]
    fn new(
        opts: &Options,
        llm_cfg: LlmConfig,
        llm_client: LlmClient,
        capture: Capture,
        screen: Screen,
        stay_connected: bool,
        observer: Option<mpsc::UnboundedSender<SessionEvent>>,
    ) -> Self {
        let initial_prompt = {
            let p = opts.prompt().trim();
            (!p.is_empty()).then(|| p.to_owned())
        };
        let mut base_context = opts.context().unwrap_or_default().trim().to_owned();
        if let Some(notes) = opts.session_context() {
            if !base_context.is_empty() {
                base_context.push_str("\n\n");
            }
            base_context.push_str("Session notes:\n");
            base_context.push_str(notes);
        }
        let actions_summary = if opts.has_local_actions() {
            let mut s = String::new();
            opts.actions.describe(&mut s);
            Some(s)
        } else {
            None
        };
        let grounder_client = llm_cfg
            .grounder
            .as_ref()
            .filter(|g| g.is_ready())
            .and_then(|g| match LlmClient::new(g.to_llm_config()) {
                Ok(client) => Some(client),
                Err(e) => {
                    let clean = redact_secret(&format!("{e:#}"), g.resolve_api_key().as_deref());
                    eprintln!("[LLM] Grounder unavailable: {clean}");
                    None
                }
            });
        let run_control = Arc::new(AgentRunControl::new(
            llm_cfg.physical_input_priority,
            llm_cfg.action_speed,
            CancellationToken::new(),
        ));
        Self {
            mode: opts.mode,
            llm_cfg,
            llm_client,
            grounder_client,
            capture,
            screen,
            stay_connected,
            task_memory_enabled: opts.task_memory_enabled(),
            initial_prompt,
            base_context,
            actions_summary,
            observer,
            run_control,
            cancel: CancellationToken::new(),
        }
    }

    pub fn set_run_control(&mut self, rc: Arc<AgentRunControl>) {
        self.cancel = rc.cancel_token().clone();
        self.run_control = rc;
    }

    pub fn set_cancel_token(&mut self, cancel: CancellationToken) {
        self.cancel = cancel;
    }

    async fn acquire_fresh_frame(
        &self,
        frame_buffer: &LiveFrameBuffer,
        incoming: &Incoming,
        step_tag: &str,
    ) -> Result<(Option<u64>, VideoFrame)> {
        let capture = &self.capture;
        acquire_fresh_frame_with(
            frame_buffer,
            LIVE_FRAME_MAX_AGE,
            LIVE_FRAME_WAIT_STEP,
            LIVE_FRAME_STALL_WAIT,
            || async move {
                let raw_jpeg = capture
                    .jpeg()
                    .await
                    .context("Failed to capture screen JPEG")?;
                Ok(VideoFrame::jpeg(raw_jpeg))
            },
            |stale_age| async move {
                let notice = format!("{step_tag} 等待屏幕画面恢复…");
                self.emit_log(match stale_age {
                    Some(age) => format!(
                        "实时画面已停顿 {:.1}s（超过 {}s 新鲜度阈值），等待屏幕画面恢复…",
                        age.as_secs_f64(),
                        LIVE_FRAME_MAX_AGE.as_secs()
                    ),
                    None => "实时画面暂不可用，等待屏幕画面恢复…".to_owned(),
                });
                Self::send_status(incoming, &notice).await;
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Status {
                        text: notice,
                        tone: Tone::Warning,
                    });
                }
            },
        )
        .await
    }

    fn emit_log(&self, message: String) {
        println!("[LLM] {message}");
        if let Some(obs) = &self.observer {
            let _ = obs.send(SessionEvent::Log(message));
        }
    }

    async fn send_dc_recv(incoming: &Incoming, event: Value) -> Result<()> {
        incoming
            .send(json!({
                "kind": "dc_recv",
                "raw": event.to_string(),
            }))
            .await
    }

    async fn send_status(incoming: &Incoming, text: &str) {
        let _ = Self::send_dc_recv(
            incoming,
            json!({
                "type": "computer.label.updated",
                "title": text,
            }),
        )
        .await;
    }

    async fn send_release(incoming: &Incoming, seq: u64) {
        let _ = Self::send_dc_recv(
            incoming,
            json!({
                "type": "computer.commands",
                "updates": [{
                    "op": "ready",
                    "command_id": format!("llm_release_{seq}"),
                    "command": { "type": "computer.release" }
                }]
            }),
        )
        .await;
    }

    async fn run(mut self, peer: session::Peer) -> Result<()> {
        crate::policy::apply_policy_to_llm_config(&mut self.llm_cfg);
        let session::Peer {
            incoming,
            outgoing,
            ready: _ready,
        } = peer;

        let dynamic_context = Arc::new(Mutex::new(String::new()));
        let frame_buffer = Arc::new(LiveFrameBuffer::new());
        let (goal_tx, mut goal_rx) = mpsc::unbounded_channel::<String>();
        let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<Value>();
        let (frame_ready_tx, mut frame_ready_rx) = watch::channel(false);

        // Dedicated non-blocking pump for `peer.outgoing`.
        // CRITICAL: Every `Packet::Frame(frame, delivery)` is stored into `LiveFrameBuffer` (zero-copy
        // screen-share source) and must call `delivery.transmit(...)` promptly so `Session::frames()`
        // never stalls and `Freshness::authorize` stays fresh.
        let pump_ctx = dynamic_context.clone();
        let pump_frames = frame_buffer.clone();
        let pump_handle = tokio::spawn(async move {
            pump_outgoing(
                outgoing,
                pump_frames,
                frame_ready_tx,
                goal_tx,
                ack_tx,
                pump_ctx,
            )
            .await
        });

        // Establish virtual session immediately so `Session::startup()` succeeds.
        Self::send_dc_recv(
            &incoming,
            json!({
                "type": "session.created",
                "style_profile": "ink",
            }),
        )
        .await?;

        self.emit_log(format!(
            "LLM backend ready: {} [mode: {}]",
            self.llm_cfg.display_label(),
            self.llm_cfg.agent_mode.short_label()
        ));

        // Wait for at least one captured frame to be marked delivered before issuing commands.
        timeout(FIRST_FRAME_TIMEOUT, frame_ready_rx.wait_for(|&ok| ok))
            .await
            .context("Timed out waiting for initial screen frame delivery")?
            .context("Frame pump stopped before first frame")?;

        let mut esc_guard = match GlobalEscStop::start() {
            Ok((guard, rx)) => Some((guard, rx)),
            Err(e) => {
                eprintln!("[LLM] Global double-Esc stop hook unavailable: {e:#}");
                None
            }
        };

        let mut pending_goal = self.initial_prompt.clone();
        let mut goal_counter: u64 = 0;
        let mut preserve_last_status = false;

        loop {
            let goal = match pending_goal.take() {
                Some(g) => g,
                None => {
                    if !self.stay_connected {
                        break;
                    }
                    if !preserve_last_status {
                        Self::send_status(
                            &incoming,
                            &format!(
                                "就绪 · {} ({})",
                                self.llm_cfg.model.trim(),
                                self.llm_cfg.agent_mode.short_label()
                            ),
                        )
                        .await;
                    }
                    match goal_rx.recv().await {
                        Some(g) => g,
                        None => break,
                    }
                }
            };
            preserve_last_status = false;

            goal_counter += 1;
            self.emit_log(format!("Goal #{goal_counter}: {goal}"));
            let goal_started = Instant::now();
            let goal_stats = Arc::new(Mutex::new(GoalStats::default()));

            // Drain stale acks from any prior interrupted goal.
            while ack_rx.try_recv().is_ok() {}

            let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<String>();
            let mut active_goal_rx = goal_rx;
            let goal_outcome = {
                let run_fut = self.execute_goal(
                    goal_counter,
                    &goal,
                    &incoming,
                    &mut ack_rx,
                    &dynamic_context,
                    &frame_buffer,
                    &mut steer_rx,
                    &goal_stats,
                );
                let esc_fut = async {
                    if let Some((_, rx)) = &mut esc_guard {
                        let _ = rx.wait_for(|&stopped| stopped).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                // Forward mid-task user text as live steering unless the user explicitly enters
                // a stop/pause/resume/reset command, preserving context just like Skydive.
                let steer_pump = async {
                    if !self.stay_connected {
                        return std::future::pending::<GoalOutcome>().await;
                    }
                    loop {
                        match active_goal_rx.recv().await {
                            Some(next) => match classify_steer_text(&next) {
                                SteerAction::Stop => return GoalOutcome::UserStopped,
                                SteerAction::Pause => {
                                    self.run_control.pause();
                                    let msg = "已暂停，说“继续”或点继续恢复";
                                    Self::send_status(&incoming, msg).await;
                                    if let Some(obs) = &self.observer {
                                        let _ = obs.send(SessionEvent::Status {
                                            text: msg.to_owned(),
                                            tone: Tone::Warning,
                                        });
                                    }
                                }
                                SteerAction::Resume => {
                                    self.run_control.resume();
                                    let msg = "已继续";
                                    Self::send_status(&incoming, msg).await;
                                    if let Some(obs) = &self.observer {
                                        let _ = obs.send(SessionEvent::Status {
                                            text: msg.to_owned(),
                                            tone: Tone::Info,
                                        });
                                    }
                                    let _ = steer_tx.send(
                                        "[用户已恢复操作：刚才暂停期间可能已手动操作鼠标键盘，请结合最新画面继续]"
                                            .to_owned(),
                                    );
                                }
                                SteerAction::NewGoal(fresh) => {
                                    return GoalOutcome::Preempted(fresh);
                                }
                                SteerAction::Steer(text) => {
                                    let _ = steer_tx.send(text);
                                }
                            },
                            None => return GoalOutcome::ChannelClosed,
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = esc_fut => GoalOutcome::EmergencyStop,
                    _ = self.cancel.cancelled() => GoalOutcome::Cancelled,
                    outcome = steer_pump => outcome,
                    res = run_fut => GoalOutcome::Finished(res),
                }
            };
            goal_rx = active_goal_rx;
            let duration_ms = goal_started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            let stats_snapshot = goal_stats.lock().map(|g| g.clone()).unwrap_or_default();

            match goal_outcome {
                GoalOutcome::Cancelled => {
                    Self::send_release(&incoming, goal_counter).await;
                    self.emit_log("会话已取消，停止当前任务".into());
                    break;
                }
                GoalOutcome::EmergencyStop => {
                    Self::send_release(&incoming, goal_counter).await;
                    let msg = "已通过双按 Esc 紧急停止 (Emergency stopped)";
                    persist_task_history(build_task_record(
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Stopped,
                        &stats_snapshot,
                        duration_ms,
                        Some(msg),
                        msg,
                    ));
                    record_goal_memory(
                        self.task_memory_enabled,
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Stopped,
                        &stats_snapshot,
                        Some(msg),
                        msg,
                    );
                    self.emit_log(msg.to_owned());
                    Self::send_status(&incoming, msg).await;
                    if let Some(obs) = &self.observer {
                        let _ = obs.send(SessionEvent::Status {
                            text: msg.to_owned(),
                            tone: Tone::Warning,
                        });
                    }
                    // Recreate the hook in interactive mode so subsequent goals can also be stopped.
                    esc_guard = if self.stay_connected {
                        GlobalEscStop::start().ok()
                    } else {
                        None
                    };
                    if !self.stay_connected {
                        let _ = Self::send_dc_recv(
                            &incoming,
                            json!({ "type": "session.closed", "reason": "emergency_stop" }),
                        )
                        .await;
                        break;
                    }
                }
                GoalOutcome::UserStopped => {
                    Self::send_release(&incoming, goal_counter).await;
                    let msg = "已按用户指令停止当前任务";
                    persist_task_history(build_task_record(
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Stopped,
                        &stats_snapshot,
                        duration_ms,
                        Some(msg),
                        msg,
                    ));
                    record_goal_memory(
                        self.task_memory_enabled,
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Stopped,
                        &stats_snapshot,
                        Some(msg),
                        msg,
                    );
                    self.emit_log(msg.to_owned());
                    Self::send_status(&incoming, msg).await;
                    if let Some(obs) = &self.observer {
                        let _ = obs.send(SessionEvent::Status {
                            text: msg.to_owned(),
                            tone: Tone::Warning,
                        });
                    }
                    if !self.stay_connected {
                        let _ = Self::send_dc_recv(
                            &incoming,
                            json!({ "type": "session.closed", "reason": "user_stopped" }),
                        )
                        .await;
                        break;
                    }
                }
                GoalOutcome::Preempted(next_goal) => {
                    Self::send_release(&incoming, goal_counter).await;
                    persist_task_history(build_task_record(
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Stopped,
                        &stats_snapshot,
                        duration_ms,
                        Some("已切换至新任务"),
                        "已切换至新任务",
                    ));
                    record_goal_memory(
                        self.task_memory_enabled,
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Stopped,
                        &stats_snapshot,
                        Some("已切换至新任务"),
                        "已切换至新任务",
                    );
                    self.emit_log("Switching to newer user instruction".into());
                    pending_goal = Some(next_goal);
                }
                GoalOutcome::ChannelClosed => break,
                GoalOutcome::Finished(Ok(())) => {
                    let outcome = if stats_snapshot.stopped_early {
                        TaskOutcome::Stopped
                    } else {
                        TaskOutcome::Completed
                    };
                    persist_task_history(build_task_record(
                        &goal,
                        &self.llm_cfg,
                        outcome,
                        &stats_snapshot,
                        duration_ms,
                        None,
                        "任务已完成",
                    ));
                    record_goal_memory(
                        self.task_memory_enabled,
                        &goal,
                        &self.llm_cfg,
                        outcome,
                        &stats_snapshot,
                        None,
                        "任务已完成",
                    );
                    preserve_last_status = true;
                    if !self.stay_connected {
                        sleep(Duration::from_millis(120)).await;
                        let _ = Self::send_dc_recv(
                            &incoming,
                            json!({ "type": "session.closed", "reason": "completed" }),
                        )
                        .await;
                        break;
                    }
                }
                GoalOutcome::Finished(Err(err)) => {
                    preserve_last_status = true;
                    let secret = self.llm_cfg.resolve_api_key();
                    let clean = redact_secret(&format!("{err:#}"), secret.as_deref());
                    let err_summary = format!("执行失败: {clean}");
                    persist_task_history(build_task_record(
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Failed,
                        &stats_snapshot,
                        duration_ms,
                        Some(&err_summary),
                        &err_summary,
                    ));
                    record_goal_memory(
                        self.task_memory_enabled,
                        &goal,
                        &self.llm_cfg,
                        TaskOutcome::Failed,
                        &stats_snapshot,
                        Some(&err_summary),
                        &err_summary,
                    );
                    eprintln!("[LLM ERROR] {clean}");
                    self.emit_log(err_summary.clone());
                    Self::send_status(&incoming, &err_summary).await;
                    if let Some(obs) = &self.observer {
                        let _ = obs.send(SessionEvent::Status {
                            text: err_summary,
                            tone: Tone::Error,
                        });
                    }
                    if !self.stay_connected {
                        pump_handle.abort();
                        return Err(anyhow!("{clean}"));
                    }
                }
            }
        }

        pump_handle.abort();
        Ok(())
    }

    async fn dispatch_commands(
        &self,
        goal_id: u64,
        step: u32,
        commands: Vec<Value>,
        incoming: &Incoming,
        ack_rx: &mut mpsc::UnboundedReceiver<Value>,
    ) -> Result<(Vec<String>, bool, bool, bool)> {
        if commands.is_empty() {
            return Ok((
                vec!["- no commands executed".to_owned()],
                false,
                false,
                false,
            ));
        }
        if !self.run_control.wait_ready(false).await {
            return Ok((
                vec!["- execution cancelled".to_owned()],
                false,
                false,
                false,
            ));
        }

        let mut updates = Vec::with_capacity(commands.len());
        let mut id_to_kind: HashMap<String, String> = HashMap::with_capacity(commands.len());
        let mut id_is_acting: HashMap<String, bool> = HashMap::with_capacity(commands.len());
        let mut expected_ids = Vec::with_capacity(commands.len());

        for (idx, cmd) in commands.into_iter().enumerate() {
            let cmd_id = format!("llm_{goal_id}_{step}_{idx}");
            let kind = cmd["type"].as_str().unwrap_or("unknown").to_owned();
            id_to_kind.insert(cmd_id.clone(), kind);
            id_is_acting.insert(cmd_id.clone(), is_acting_command(&cmd));
            expected_ids.push(cmd_id.clone());
            updates.push(json!({
                "op": "ready",
                "command_id": cmd_id,
                "command": cmd,
            }));
        }

        Self::send_dc_recv(
            incoming,
            json!({
                "type": "computer.commands",
                "updates": updates,
            }),
        )
        .await?;

        let outcomes = match wait_for_command_results(ack_rx, &expected_ids, &self.cancel).await {
            Ok(o) => o,
            Err(e)
                if e.chain().any(|c| {
                    c.to_string()
                        .contains("Timed out waiting for command execution results")
                }) =>
            {
                let msg =
                    "指令执行回执超时（可能已发送）；下一次发送类操作将要求重新确认。".to_owned();
                return Ok((vec![format!("- {msg}")], false, false, true));
            }
            Err(e) => return Err(e),
        };
        let mut notes = Vec::with_capacity(expected_ids.len());
        let mut confirm_rejected = false;
        let mut succeeded_count = 0usize;
        let mut failed_count = 0usize;
        let mut acting_attempted = 0usize;
        let mut acting_ok = 0usize;
        let mut executed_kinds = Vec::with_capacity(expected_ids.len());
        for id in &expected_ids {
            let kind = id_to_kind.get(id).map(String::as_str).unwrap_or("command");
            let ok = outcomes.get(id).copied().unwrap_or(false);
            if id_is_acting.get(id).copied().unwrap_or(false) {
                acting_attempted += 1;
                if ok {
                    acting_ok += 1;
                }
            }
            if ok {
                succeeded_count += 1;
            } else {
                failed_count += 1;
            }
            if kind == "computer.confirm" {
                crate::policy::record_audit(
                    "gui",
                    "confirm_dangerous",
                    id,
                    ok,
                    if ok {
                        "用户批准高危操作确认"
                    } else {
                        "用户拒绝或超时取消高危操作确认"
                    },
                );
                if !ok {
                    confirm_rejected = true;
                }
            } else {
                executed_kinds.push(kind);
            }
            notes.push(format!(
                "- {kind}: {}",
                if ok { "succeeded" } else { "failed" }
            ));
        }
        if !executed_kinds.is_empty() {
            let summary_target = executed_kinds.join(",");
            let detail =
                format!("goal={goal_id} step={step} ok={succeeded_count} fail={failed_count}");
            crate::policy::record_audit(
                "gui",
                "exec_batch",
                &summary_target,
                !confirm_rejected && failed_count == 0,
                &detail,
            );
        }
        let all_acting_failed = acting_attempted > 0 && acting_ok == 0;
        Ok((notes, confirm_rejected, all_acting_failed, false))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_goal(
        &self,
        goal_id: u64,
        goal: &str,
        incoming: &Incoming,
        ack_rx: &mut mpsc::UnboundedReceiver<Value>,
        dynamic_context: &Arc<Mutex<String>>,
        frame_buffer: &Arc<LiveFrameBuffer>,
        steering_rx: &mut mpsc::UnboundedReceiver<String>,
        goal_stats: &Arc<Mutex<GoalStats>>,
    ) -> Result<()> {
        // Level 1: Zero-model instant local command routing (~1ms, 0 tokens).
        if !self.run_control.wait_ready(false).await || self.cancel.is_cancelled() {
            Self::send_release(incoming, goal_id).await;
            return Ok(());
        }
        if self.llm_cfg.instant_commands
            && !self.llm_cfg.realtime_game_mode
            && let Some(matched) = instant::try_match(goal)
        {
            update_goal_stats(goal_stats, |s| s.steps = 1);
            self.emit_log(format!(
                "Instant command (0 tokens): {}",
                matched.description
            ));
            Self::send_status(incoming, &format!("瞬间执行 · {}", matched.description)).await;

            let batch = apply_command_policy(matched.commands, goal, self.screen, &self.llm_cfg, 1);
            for note in &batch.notes {
                self.emit_log(note.clone());
            }

            let (_, confirm_rejected, _, _) = self
                .dispatch_commands(goal_id, 0, batch.commands, incoming, ack_rx)
                .await?;
            if confirm_rejected {
                let notice = "高危操作未获确认，当前任务已停止。";
                self.emit_log(notice.to_owned());
                Self::send_status(incoming, notice).await;
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = notice.to_owned();
                });
                return Ok(());
            }

            let summary = match self.llm_cfg.agent_mode {
                AgentMode::DryRun => format!("演练预览（0 tokens）：{}", matched.description),
                AgentMode::Guide
                    if batch.notes.iter().any(|n| n.contains("Guide mode blocked")) =>
                {
                    format!("Guide 模式已拦截执行：{}", matched.description)
                }
                _ => format!("已完成（0 tokens）：{}", matched.description),
            };
            self.emit_log(summary.clone());
            Self::send_status(incoming, &summary).await;
            update_goal_stats(goal_stats, |s| s.summary = summary.clone());
            return Ok(());
        }

        // Recall relevant cross-session task memory once per goal (shared by Gemini Live and multi-LLM loops).
        let recalled_memory = if self.task_memory_enabled {
            let recalled = crate::task_memory::recall_for_goal(
                goal,
                crate::task_memory::DEFAULT_MAX_INJECT_ENTRIES,
                crate::task_memory::DEFAULT_MAX_INJECT_CHARS,
            );
            if recalled.is_some() {
                self.emit_log("已加载跨会话任务记忆上下文".to_owned());
            }
            recalled
        } else {
            None
        };

        // Route Gemini Live real-time screen-share WebSocket provider to the bidirectional live engine.
        if self.llm_cfg.is_live_stream() {
            let effective_context = {
                let extra = dynamic_context
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                compose_effective_context(&self.base_context, &extra, recalled_memory.as_deref())
            };
            struct DriverLiveHost<'a> {
                driver: &'a AgentDriver,
                goal_id: u64,
                incoming: &'a Incoming,
                ack_rx: &'a mut mpsc::UnboundedReceiver<Value>,
                frame_buffer: &'a Arc<LiveFrameBuffer>,
                goal_stats: &'a Arc<Mutex<GoalStats>>,
            }
            impl LiveHost for DriverLiveHost<'_> {
                fn log(&mut self, msg: String) {
                    self.driver.emit_log(msg);
                }
                fn status<'a>(&'a mut self, msg: String) -> BoxFuture<'a, ()> {
                    Box::pin(async move {
                        AgentDriver::send_status(self.incoming, &msg).await;
                    })
                }
                fn exec_batch<'a>(
                    &'a mut self,
                    step: u32,
                    commands: Vec<Value>,
                    hint: String,
                ) -> BoxFuture<'a, BatchExecResult> {
                    Box::pin(async move {
                        update_goal_stats(self.goal_stats, |s| s.steps = s.steps.max(step));
                        let prepared = apply_command_policy(
                            commands,
                            &hint,
                            self.driver.screen,
                            &self.driver.llm_cfg,
                            step as usize,
                        );
                        for note in &prepared.notes {
                            self.driver.emit_log(note.clone());
                        }
                        let (notes, rejected, _, _) = self
                            .driver
                            .dispatch_commands(
                                self.goal_id,
                                step,
                                prepared.commands,
                                self.incoming,
                                self.ack_rx,
                            )
                            .await?;
                        Ok((notes, rejected))
                    })
                }
                fn resolve_action<'a>(
                    &'a mut self,
                    action: &'a AgentAction,
                ) -> BoxFuture<'a, ActionResolveResult> {
                    Box::pin(async move {
                        let use_uia = self.driver.mode == Mode::Windows
                            && self.driver.llm_cfg.effective_uia_enabled();
                        let uia = if use_uia {
                            let ((origin_x, origin_y), (cap_w, cap_h)) =
                                self.driver.capture.live_geometry();
                            win_uia::snapshot_foreground_with_capture(
                                self.driver.screen.width,
                                self.driver.screen.height,
                                origin_x,
                                origin_y,
                                cap_w,
                                cap_h,
                                UIA_MAX_ELEMENTS,
                            )
                            .await
                        } else {
                            None
                        };
                        if let Some(snap) = uia.as_ref()
                            && is_sensitive_foreground(snap)
                        {
                            crate::policy::record_audit(
                                "gui",
                                "privacy_pause",
                                &snap.process_name,
                                false,
                                SENSITIVE_APP_PAUSE_NOTICE,
                            );
                            update_goal_stats(self.goal_stats, |s| {
                                s.privacy_paused = true;
                                s.stopped_early = true;
                                s.summary = SENSITIVE_APP_PAUSE_NOTICE.to_owned();
                            });
                            self.driver.emit_log(SENSITIVE_APP_PAUSE_NOTICE.to_owned());
                            AgentDriver::send_status(self.incoming, SENSITIVE_APP_PAUSE_NOTICE)
                                .await;
                            return Err(SENSITIVE_APP_PAUSE_NOTICE.to_owned());
                        }
                        if let Some(snap) = uia.as_ref() {
                            record_observed_app(self.goal_stats, &snap.process_name);
                        }
                        match resolve_uia_element_action(action, uia.as_ref(), self.driver.screen) {
                            Ok(Some(cmds)) => return Ok(Some(cmds)),
                            Err(err) => return Err(err),
                            Ok(None) => {}
                        }
                        if let AgentAction::Point {
                            target,
                            button,
                            count,
                        } = action
                            && let Some(grounder) = &self.driver.grounder_client
                        {
                            let (_, raw_frame) = self
                                .driver
                                .acquire_fresh_frame(self.frame_buffer, self.incoming, "[定位器]")
                                .await
                                .map_err(|e| format!("Capture failed for grounder: {e:#}"))?;
                            let sensitive_rects = uia
                                .as_ref()
                                .map(|s| {
                                    clamp_sensitive_rects(
                                        &s.sensitive_rects,
                                        self.driver.screen.width,
                                        self.driver.screen.height,
                                    )
                                })
                                .unwrap_or_default();
                            // Always pass a clean, privacy-masked frame (no grid, no click/drag markers) to Grounder.
                            let prepared_frames = prepare_video_frame_with_privacy_async(
                                &raw_frame,
                                self.driver.screen.width,
                                self.driver.screen.height,
                                self.driver.llm_cfg.max_image_width,
                                false,
                                &[],
                                &sensitive_rects,
                            )
                            .await
                            .map_err(|e| format!("Failed preparing clean grounder frame: {e:#}"))?;
                            let clean_meta = prepared_frames.annotated.prepared;
                            let clean_b64 = BASE64.encode(&prepared_frames.clean_jpeg);
                            match grounder
                                .locate_target(
                                    &clean_b64,
                                    clean_meta.sent_width,
                                    clean_meta.sent_height,
                                    target,
                                )
                                .await
                            {
                                Ok(Some((gx, gy))) => {
                                    let px = (gx * clean_meta.scale_x).round().clamp(
                                        0.0,
                                        f64::from(self.driver.screen.width.saturating_sub(1)),
                                    ) as i64;
                                    let py = (gy * clean_meta.scale_y).round().clamp(
                                        0.0,
                                        f64::from(self.driver.screen.height.saturating_sub(1)),
                                    ) as i64;
                                    return Ok(Some(vec![json!({
                                        "type": "computer.click",
                                        "x": px,
                                        "y": py,
                                        "button": button,
                                        "count": (*count).clamp(1, 3),
                                    })]));
                                }
                                Ok(None) => return Ok(None),
                                Err(err) => {
                                    let g_secret = self
                                        .driver
                                        .llm_cfg
                                        .grounder
                                        .as_ref()
                                        .and_then(|g| g.resolve_api_key());
                                    let clean_err =
                                        redact_secret(&format!("{err:#}"), g_secret.as_deref());
                                    record_goal_lesson(
                                        self.goal_stats,
                                        format!("定位「{target}」失败，需改用更具体描述或像素坐标"),
                                    );
                                    return Err(format!("Grounder failed: {clean_err}"));
                                }
                            }
                        }
                        Ok(None)
                    })
                }
            }
            let mut host = DriverLiveHost {
                driver: self,
                goal_id,
                incoming,
                ack_rx,
                frame_buffer,
                goal_stats,
            };
            let live_res = run_live_goal(
                goal,
                self.screen,
                &self.llm_cfg,
                &effective_context,
                frame_buffer,
                Some(&self.capture),
                steering_rx,
                &mut host,
            )
            .await;
            if live_res.is_ok() {
                update_goal_stats(goal_stats, |s| {
                    if s.summary.is_empty() {
                        s.summary = "Gemini Live 任务已完成".to_owned();
                    }
                });
            }
            return live_res;
        }

        let mut history: Vec<LlmMessage> = Vec::new();
        let mut last_feedback = String::new();
        // 0 means unlimited: keep looping until the model sets `done: true` (or user double-Esc).
        let max_steps = self.llm_cfg.max_steps;
        let mode_label = if self.llm_cfg.realtime_game_mode {
            "Game"
        } else {
            self.llm_cfg.agent_mode.short_label()
        };
        let model_name = self.llm_cfg.model.trim();
        let draw_grid = self.llm_cfg.effective_coordinate_grid();
        let use_uia = self.mode == Mode::Windows && self.llm_cfg.effective_uia_enabled();
        let mut diff_detector = FrameDiffDetector::new();
        let mut last_frame_seq: u64 = 0;
        let mut prev_turn_was_passive = false;
        let mut last_markers: Vec<ActionMarker> = Vec::new();
        let mut stale_acting_streak: u32 = 0;
        let mut loop_guard = ActionLoopGuard::default();
        let mut no_ack_tracker = NoAckTracker::default();
        let mut consecutive_parse_failures: u32 = 0;
        let mut total_usage = LlmUsage::default();
        let mut total_cost_usd: f64 = 0.0;
        let primary_free_local = is_free_local_preset(&self.llm_cfg.preset, &self.llm_cfg.base_url);
        let mut step: u32 = 0;

        loop {
            // Pause gate: while paused, do not send the next model inference request or burn tokens.
            if !self.run_control.wait_ready(false).await || self.cancel.is_cancelled() {
                Self::send_release(incoming, goal_id).await;
                update_goal_stats(goal_stats, |s| s.stopped_early = true);
                return Ok(());
            }
            if should_trip_budget_circuit(total_cost_usd, self.llm_cfg.max_budget_usd) {
                let limit = self.llm_cfg.max_budget_usd.unwrap_or(0.0);
                Self::send_release(incoming, goal_id).await;
                let usage_desc = format_usage_summary(total_usage, total_cost_usd);
                let msg = format!(
                    "已触发单任务费用熔断：预估费用 ${total_cost_usd:.4} 达到上限 ${limit:.4}（{usage_desc}）"
                );
                self.emit_log(msg.clone());
                Self::send_status(incoming, &msg).await;
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Status {
                        text: msg.clone(),
                        tone: Tone::Warning,
                    });
                }
                record_goal_lesson(goal_stats, "任务触发单任务费用上限熔断，后续应减少无效步数");
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = msg;
                });
                return Ok(());
            }

            step = step.saturating_add(1);
            if max_steps > 0 && step > max_steps {
                let usage_tail = format_usage_summary(total_usage, total_cost_usd);
                let msg = if usage_tail.is_empty() {
                    format!("已达最大步数限制 ({max_steps} 步)")
                } else {
                    format!("已达最大步数限制 ({max_steps} 步 · {usage_tail})")
                };
                self.emit_log(msg.clone());
                Self::send_status(incoming, &msg).await;
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = msg;
                });
                return Ok(());
            }
            update_goal_stats(goal_stats, |s| s.steps = step);

            let step_tag = if max_steps == 0 {
                format!("[第 {step} 步]")
            } else {
                format!("[{step}/{max_steps}]")
            };

            // Collect any live mid-task user corrections/instructions sent while previous step ran.
            let mut live_steerings = Vec::new();
            while let Ok(note) = steering_rx.try_recv() {
                let t = note.trim();
                if !t.is_empty() {
                    self.emit_log(format!("Live steering received: {t}"));
                    live_steerings.push(t.to_owned());
                }
            }

            Self::send_status(
                incoming,
                &format!(
                    "{step_tag} {mode_label} · {}…",
                    if use_uia {
                        "实时画面与 UIA 感知中"
                    } else {
                        "获取实时屏幕流"
                    }
                ),
            )
            .await;

            // 1. After an acting step, wait briefly for a post-action frame so screenshot & UIA stay synchronized.
            if step > 1 && !prev_turn_was_passive {
                let _ = frame_buffer
                    .wait_next(last_frame_seq, POST_ACTION_FRAME_SYNC_TIMEOUT)
                    .await;
            }

            // 2. Capture raw physical-coordinate Windows UIA snapshot using live capture geometry
            //    (automatically skipped in game mode). Must run before frame encoding so sensitive
            //    password fields / security apps are masked or blocked before any upload.
            let raw_uia_opt = if use_uia {
                let ((origin_x, origin_y), (cap_w, cap_h)) = self.capture.live_geometry();
                win_uia::snapshot_foreground_with_capture(
                    self.screen.width,
                    self.screen.height,
                    origin_x,
                    origin_y,
                    cap_w,
                    cap_h,
                    UIA_MAX_ELEMENTS,
                )
                .await
            } else {
                None
            };

            if let Some(snap) = raw_uia_opt.as_ref()
                && is_sensitive_foreground(snap)
            {
                crate::policy::record_audit(
                    "gui",
                    "privacy_pause",
                    &snap.process_name,
                    false,
                    SENSITIVE_APP_PAUSE_NOTICE,
                );
                Self::send_release(incoming, goal_id).await;
                self.emit_log(SENSITIVE_APP_PAUSE_NOTICE.to_owned());
                Self::send_status(incoming, SENSITIVE_APP_PAUSE_NOTICE).await;
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Status {
                        text: SENSITIVE_APP_PAUSE_NOTICE.to_owned(),
                        tone: Tone::Warning,
                    });
                }
                update_goal_stats(goal_stats, |s| {
                    s.privacy_paused = true;
                    s.stopped_early = true;
                    s.summary = SENSITIVE_APP_PAUSE_NOTICE.to_owned();
                });
                return Ok(());
            }
            if let Some(snap) = raw_uia_opt.as_ref() {
                record_observed_app(goal_stats, &snap.process_name);
            }

            let sensitive_rects = raw_uia_opt
                .as_ref()
                .map(|snap| {
                    clamp_sensitive_rects(
                        &snap.sensitive_rects,
                        self.screen.width,
                        self.screen.height,
                    )
                })
                .unwrap_or_default();

            // 3. Grab latest live screen frame from the shared `LiveFrameBuffer`, apply privacy masking
            //    off-executor via `spawn_blocking`, produce both annotated (primary) and clean (grounder)
            //    privacy-masked JPEGs, and measure visual change.
            let (agent_frames, frame_delta) = {
                let gate_threshold = if self.llm_cfg.realtime_game_mode
                    && prev_turn_was_passive
                    && live_steerings.is_empty()
                {
                    self.llm_cfg.frame_diff_threshold
                } else {
                    0.0
                };
                let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
                loop {
                    let (seq_opt, live_raw) = self
                        .acquire_fresh_frame(frame_buffer, incoming, &step_tag)
                        .await?;
                    if let Some(seq) = seq_opt {
                        last_frame_seq = seq;
                    }
                    let prepared_frames = prepare_video_frame_with_privacy_async(
                        &live_raw,
                        self.screen.width,
                        self.screen.height,
                        self.llm_cfg.max_image_width,
                        draw_grid,
                        &last_markers,
                        &sensitive_rects,
                    )
                    .await?;
                    let delta = diff_detector.peek_diff(&prepared_frames.annotated.signature);
                    if gate_threshold <= 0.0
                        || tokio::time::Instant::now() >= wait_deadline
                        || delta >= gate_threshold
                    {
                        diff_detector.commit(prepared_frames.annotated.signature.clone());
                        break (prepared_frames, delta);
                    }
                    let _ = frame_buffer
                        .wait_next(last_frame_seq, Duration::from_millis(180))
                        .await;
                }
            };
            let prepared = agent_frames.annotated.prepared;
            let clean_jpeg = agent_frames.clean_jpeg;
            let b64 = BASE64.encode(&prepared.jpeg);

            // Detect action stall (e.g. clicking the wrong coordinate repeatedly with zero visual response).
            if step > 1 && !prev_turn_was_passive && frame_delta < 0.004 {
                stale_acting_streak += 1;
                if stale_acting_streak == 2 {
                    record_goal_lesson(
                        goal_stats,
                        format!(
                            "第 {step} 步连续 2 次操作后画面无明显变化，需先确认窗口焦点或改用 UIA/精准坐标"
                        ),
                    );
                }
            } else {
                stale_acting_streak = 0;
            }
            if should_trip_stale_circuit(stale_acting_streak) {
                Self::send_release(incoming, goal_id).await;
                let usage_tail = format_usage_summary(total_usage, total_cost_usd);
                let msg = if usage_tail.is_empty() {
                    format!(
                        "连续 {stale_acting_streak} 步操作后画面无明显变化，已自动暂停熔断（请检查目标窗口焦点或调整指令）。"
                    )
                } else {
                    format!(
                        "连续 {stale_acting_streak} 步操作后画面无明显变化，已自动暂停熔断（{usage_tail}）。"
                    )
                };
                self.emit_log(msg.clone());
                Self::send_status(incoming, &msg).await;
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Status {
                        text: msg.clone(),
                        tone: Tone::Warning,
                    });
                }
                record_goal_lesson(
                    goal_stats,
                    format!(
                        "连续 {stale_acting_streak} 步画面无变化触发停滞熔断，下次需核对窗口焦点与目标控件"
                    ),
                );
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = msg;
                });
                return Ok(());
            }

            let uia_prompt = raw_uia_opt
                .as_ref()
                .map(|snap| {
                    let scaled = scale_uia_snapshot(snap, prepared.scale_x, prepared.scale_y);
                    win_uia::format_for_prompt(&scaled)
                })
                .filter(|s| !s.trim().is_empty());

            // 3. Build user prompt for this visual turn.
            let step_desc = if max_steps == 0 {
                format!("Step {step} (unlimited; set done=true only when complete).")
            } else {
                format!("Step {step}/{max_steps}.")
            };
            let mut user_text = if step == 1 {
                format!(
                    "User goal: {goal}\n\
                     Current screenshot resolution: {}x{} (physical screen: {}x{}).\n\
                     Inspect the screenshot and respond with strict JSON.",
                    prepared.sent_width,
                    prepared.sent_height,
                    self.screen.width,
                    self.screen.height
                )
            } else {
                format!(
                    "User goal: {goal}\n\
                     {step_desc} Current screenshot resolution: {}x{} (visual_change={frame_delta:.3}).\n\
                     Previous step feedback:\n{last_feedback}\n\
                     Verify the updated screen and emit the next JSON turn (or set done=true if complete).",
                    prepared.sent_width, prepared.sent_height
                )
            };
            if stale_acting_streak >= 2 {
                user_text.push_str(&format!(
                    "\n\n[STALL ALERT x{stale_acting_streak}]: The screen barely changed (delta={frame_delta:.4}) after your last acting commands. Inspect the red/yellow click/drag marker drawn on the screenshot—your previous coordinates likely missed the target or the window lacks focus. Adjust (x, y), use a keyboard hotkey, or try a different strategy!"
                ));
            }
            if !live_steerings.is_empty() {
                user_text.push_str("\n\n[LIVE USER STEERING / CORRECTION]:\n");
                user_text.push_str(&live_steerings.join("\n"));
            }
            if let Some(uia) = uia_prompt {
                user_text.push_str("\n\n[Windows UIA Elements]\n");
                user_text.push_str(&uia);
            }

            // Retain the previous frame in real-time game mode (2-frame visual trail: before + after)
            // so the model can perceive movement/outcomes; keep 1 frame in standard desktop mode.
            let keep_prev_images = usize::from(self.llm_cfg.realtime_game_mode);
            let mut kept = 0usize;
            for prev in history.iter_mut().rev() {
                if prev.image_jpeg_b64.is_some() {
                    if kept < keep_prev_images {
                        kept += 1;
                    } else {
                        prev.image_jpeg_b64 = None;
                    }
                }
            }
            history.push(LlmMessage {
                role: "user".to_owned(),
                text: user_text,
                image_jpeg_b64: Some(b64.clone()),
            });
            trim_history(&mut history, MAX_HISTORY_MESSAGES);

            let effective_context = {
                let extra = dynamic_context
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                compose_effective_context(&self.base_context, &extra, recalled_memory.as_deref())
            };

            let system_prompt = build_system_prompt(
                self.screen,
                &self.llm_cfg,
                &effective_context,
                self.actions_summary.as_deref(),
                self.mode == Mode::Windows,
            );

            // 4. Query primary vision LLM provider (with streaming status preview when supported).
            Self::send_status(
                incoming,
                &format!("{step_tag} {mode_label} · 模型推理中 ({model_name})…"),
            )
            .await;
            let obs_preview = self.observer.clone();
            let reply_with_usage = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    Self::send_release(incoming, goal_id).await;
                    update_goal_stats(goal_stats, |s| s.stopped_early = true);
                    return Ok(());
                }
                res = self
                    .llm_client
                    .chat_vision_streaming_with_usage(&system_prompt, &history, move |preview| {
                        if let Some(obs) = &obs_preview {
                            let _ = obs.send(SessionEvent::Status {
                                text: format!("▶ {preview}"),
                                tone: Tone::Info,
                            });
                        }
                    }) => res?,
            };
            if !self.run_control.wait_ready(false).await || self.cancel.is_cancelled() {
                Self::send_release(incoming, goal_id).await;
                update_goal_stats(goal_stats, |s| s.stopped_early = true);
                return Ok(());
            }
            let raw_reply = reply_with_usage.text;
            if let Some(step_usage) = reply_with_usage.usage {
                total_usage.add_assign(step_usage);
                if !primary_free_local {
                    total_cost_usd += step_usage.estimate_cost_usd(model_name);
                }
                update_goal_stats(goal_stats, |s| {
                    s.input_tokens = total_usage.prompt_tokens;
                    s.output_tokens = total_usage.completion_tokens;
                    s.estimated_cost_usd = total_cost_usd;
                });
                self.emit_log(format!(
                    "Step {step} usage: +{} tok (in:{}/out:{}) | task total: {}",
                    step_usage.total_tokens(),
                    step_usage.prompt_tokens,
                    step_usage.completion_tokens,
                    format_usage_summary(total_usage, total_cost_usd)
                ));
                if should_trip_budget_circuit(total_cost_usd, self.llm_cfg.max_budget_usd) {
                    let limit = self.llm_cfg.max_budget_usd.unwrap_or(0.0);
                    Self::send_release(incoming, goal_id).await;
                    let usage_desc = format_usage_summary(total_usage, total_cost_usd);
                    let msg = format!(
                        "已触发单任务费用熔断：预估费用 ${total_cost_usd:.4} 超过上限 ${limit:.4}（{usage_desc}）"
                    );
                    self.emit_log(msg.clone());
                    Self::send_status(incoming, &msg).await;
                    if let Some(obs) = &self.observer {
                        let _ = obs.send(SessionEvent::Status {
                            text: msg.clone(),
                            tone: Tone::Warning,
                        });
                    }
                    record_goal_lesson(
                        goal_stats,
                        "任务触发单任务费用上限熔断，后续应减少无效步数",
                    );
                    update_goal_stats(goal_stats, |s| {
                        s.stopped_early = true;
                        s.summary = msg;
                    });
                    return Ok(());
                }
            }

            let assistant_record: String = raw_reply
                .chars()
                .take(MAX_ASSISTANT_HISTORY_CHARS)
                .collect();
            history.push(LlmMessage {
                role: "assistant".to_owned(),
                text: assistant_record,
                image_jpeg_b64: None,
            });

            // 5. Parse structured turn (recover gracefully if model output was truncated JSON).
            let turn = match parse_agent_turn(&raw_reply) {
                Ok(t) => {
                    consecutive_parse_failures = 0;
                    t
                }
                Err(parse_err) => {
                    consecutive_parse_failures += 1;
                    self.emit_log(format!(
                        "Step {step} JSON parse failed ({consecutive_parse_failures}/{MAX_CONSECUTIVE_PARSE_FAILURES}): {parse_err:#}"
                    ));
                    if consecutive_parse_failures >= MAX_CONSECUTIVE_PARSE_FAILURES {
                        return Err(parse_err);
                    }
                    last_feedback = format!(
                        "- Previous response was truncated or invalid JSON ({parse_err}). Respond with one concise, complete JSON object."
                    );
                    prev_turn_was_passive = true;
                    continue;
                }
            };
            if !turn.status.is_empty() {
                Self::send_status(incoming, &turn.status).await;
            }
            if !turn.thought.is_empty() {
                let short_thought: String = turn.thought.chars().take(160).collect();
                self.emit_log(format!("Step {step} thought: {short_thought}"));
            }

            // 6. Resolve Level 2 (UIA #N), Level 3 (Point via UIA or Grounder), and Level 4 (pixel actions),
            // then enforce AgentMode (Drive / Guide / DryRun) + safety guardrails.
            let mut raw_commands: Vec<Value> = Vec::new();
            let mut resolution_notes: Vec<String> = Vec::new();
            let mut clean_grounder_b64: Option<String> = None;

            for action in &turn.actions {
                match action {
                    AgentAction::ClickElement { index, .. }
                    | AgentAction::TypeElement { index, .. } => {
                        match resolve_uia_element_action(action, raw_uia_opt.as_ref(), self.screen)
                        {
                            Ok(Some(cmds)) => {
                                resolution_notes.push(format!(
                                    "UIA #{index} 编号直点命中（{} 条命令）",
                                    cmds.len()
                                ));
                                raw_commands.extend(cmds);
                            }
                            Ok(None) => {}
                            Err(err_msg) => {
                                record_goal_lesson(
                                    goal_stats,
                                    format!(
                                        "UIA 控件 #{index} 定位失败，需刷新界面元素或改用视觉定位"
                                    ),
                                );
                                resolution_notes.push(format!("- {err_msg}"));
                            }
                        }
                    }
                    AgentAction::Point {
                        target,
                        button,
                        count,
                    } => {
                        // First try local 0ms UIA name match before invoking any remote Grounder.
                        if let Ok(Some(cmds)) =
                            resolve_uia_element_action(action, raw_uia_opt.as_ref(), self.screen)
                        {
                            resolution_notes.push(format!(
                                "Point「{target}」本地命中 UIA 控件（0ms / 0 tokens）"
                            ));
                            raw_commands.extend(cmds);
                        } else if let Some(grounder) = &self.grounder_client {
                            Self::send_status(
                                incoming,
                                &format!("{step_tag} 定位器正在查找「{target}」…"),
                            )
                            .await;
                            // Always pass the privacy-masked clean JPEG (no coordinate grid, no click/drag markers) to Grounder.
                            if clean_grounder_b64.is_none() {
                                clean_grounder_b64 = Some(BASE64.encode(&clean_jpeg));
                            }
                            let g_b64 = clean_grounder_b64.as_deref().expect("populated above");
                            match grounder
                                .locate_target_with_usage(
                                    g_b64,
                                    prepared.sent_width,
                                    prepared.sent_height,
                                    target,
                                )
                                .await
                            {
                                Ok((found_opt, g_usage_opt)) => {
                                    if let Some(g_usage) = g_usage_opt {
                                        total_usage.add_assign(g_usage);
                                        if let Some(g_cfg) = &self.llm_cfg.grounder
                                            && !is_free_local_preset(&g_cfg.preset, &g_cfg.base_url)
                                        {
                                            total_cost_usd +=
                                                g_usage.estimate_cost_usd(g_cfg.model.trim());
                                        }
                                        update_goal_stats(goal_stats, |s| {
                                            s.input_tokens = total_usage.prompt_tokens;
                                            s.output_tokens = total_usage.completion_tokens;
                                            s.estimated_cost_usd = total_cost_usd;
                                        });
                                    }
                                    match found_opt {
                                        Some((gx, gy)) => {
                                            let px = (gx * prepared.scale_x).round().clamp(
                                                0.0,
                                                f64::from(self.screen.width.saturating_sub(1)),
                                            )
                                                as i64;
                                            let py = (gy * prepared.scale_y).round().clamp(
                                                0.0,
                                                f64::from(self.screen.height.saturating_sub(1)),
                                            )
                                                as i64;
                                            resolution_notes.push(format!(
                                                "Grounder 定位「{target}」-> ({px}, {py})"
                                            ));
                                            raw_commands.push(json!({
                                                "type": "computer.click",
                                                "x": px,
                                                "y": py,
                                                "button": button,
                                                "count": (*count).clamp(1, 3),
                                            }));
                                        }
                                        None => {
                                            record_goal_lesson(
                                                goal_stats,
                                                format!(
                                                    "定位器未命中「{target}」，可改用像素坐标或调整控件描述"
                                                ),
                                            );
                                            resolution_notes.push(format!(
                                                "- 定位器未在当前截图中找到「{target}」，请改用像素坐标或调整描述重试"
                                            ));
                                        }
                                    }
                                }
                                Err(err) => {
                                    let g_secret = self
                                        .llm_cfg
                                        .grounder
                                        .as_ref()
                                        .and_then(|g| g.resolve_api_key());
                                    let clean =
                                        redact_secret(&format!("{err:#}"), g_secret.as_deref());
                                    record_goal_lesson(
                                        goal_stats,
                                        format!("定位器调用失败（{target}），需回退像素坐标"),
                                    );
                                    resolution_notes.push(format!(
                                        "- 定位器调用失败（{target}）：{clean}，请改用像素坐标重试"
                                    ));
                                }
                            }
                        } else {
                            record_goal_lesson(
                                goal_stats,
                                format!("UIA 未命中「{target}」且无 Grounder，需改用像素坐标"),
                            );
                            resolution_notes.push(format!(
                                "- 未在 UIA 清单中找到「{target}」，且未启用双模型定位器（Grounder），请改用像素坐标 click(x, y) 重试"
                            ));
                        }
                    }
                    other => {
                        raw_commands.extend(translate_action(
                            other,
                            self.screen,
                            prepared.scale_x,
                            prepared.scale_y,
                        ));
                    }
                }
            }

            let hint = format!(
                "{} {} {}",
                turn.thought,
                turn.status,
                turn.summary.as_deref().unwrap_or_default()
            );
            let focus_ctx = raw_uia_opt
                .as_ref()
                .and_then(crate::llm::safety::focused_input_from_snapshot);
            let prepared_batch = apply_command_policy_with_context(
                raw_commands,
                &hint,
                self.screen,
                &self.llm_cfg,
                step as usize,
                focus_ctx.as_ref(),
            );

            let mut step_notes = resolution_notes;
            step_notes.extend(prepared_batch.notes);
            for note in &step_notes {
                self.emit_log(note.clone());
            }

            let mut commands = prepared_batch.commands;
            let final_text = turn
                .reply
                .as_deref()
                .or(turn.summary.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if let Some(reply_text) = final_text {
                let already_has_ink_text = commands.iter().any(|c| {
                    c["type"].as_str() == Some("computer.ink")
                        && c["tool"].as_str() == Some("text1")
                });
                if self.screen.ink && !already_has_ink_text && (turn.done || commands.is_empty()) {
                    commands.push(make_ink_text(48, 72, reply_text, "cyan", 22.0));
                }
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Reply(reply_text.to_owned()));
                }
            }

            prev_turn_was_passive = !commands.iter().any(is_acting_command);
            let turn_markers = markers_from_commands(&commands);
            if !turn_markers.is_empty() {
                last_markers = turn_markers;
            } else if prev_turn_was_passive {
                last_markers.clear();
            }

            if let Some(msg) = loop_guard.check_plan(&commands) {
                self.emit_log(msg.clone());
                Self::send_status(incoming, &msg).await;
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Status {
                        text: msg.clone(),
                        tone: Tone::Warning,
                    });
                }
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = msg;
                });
                return Ok(());
            }

            if let Some((title, detail)) =
                no_ack_tracker.consume_confirmation_if_needed(&commands, &hint)
            {
                commands.insert(0, json!({
                    "type": "computer.confirm", "title": title, "detail": detail, "high_risk": false,
                }));
            }

            // 7. Dispatch batch to Session and wait for `computer.command.results`.
            if !commands.is_empty() {
                Self::send_status(
                    incoming,
                    &format!("{step_tag} 正在执行 {} 个动作…", commands.len()),
                )
                .await;
            }
            let (exec_notes, confirm_rejected, all_acting_failed, no_ack_timeout) = self
                .dispatch_commands(goal_id, step, commands, incoming, ack_rx)
                .await?;
            if no_ack_timeout {
                no_ack_tracker.record_missing_ack();
            }
            step_notes.extend(exec_notes);
            last_feedback = step_notes.join("\n");

            if confirm_rejected {
                let notice = "高危操作未获确认，当前任务已停止。";
                self.emit_log(notice.to_owned());
                Self::send_status(incoming, notice).await;
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = notice.to_owned();
                });
                return Ok(());
            }

            if loop_guard.record_outcome(!prev_turn_was_passive, all_acting_failed) {
                let notice = "连续 3 轮操作均被系统拒绝或拦截，未执行任何有效动作，任务已自动终止（请检查窗口权限或提权限制）。";
                self.emit_log(notice.to_owned());
                Self::send_status(incoming, notice).await;
                if let Some(obs) = &self.observer {
                    let _ = obs.send(SessionEvent::Status {
                        text: notice.to_owned(),
                        tone: Tone::Warning,
                    });
                }
                update_goal_stats(goal_stats, |s| {
                    s.stopped_early = true;
                    s.summary = notice.to_owned();
                });
                return Ok(());
            }

            if turn.done {
                let done_summary = final_text.unwrap_or("Task completed");
                let usage_tail = format_usage_summary(total_usage, total_cost_usd);
                if usage_tail.is_empty() {
                    self.emit_log(format!("Done in {step} step(s): {done_summary}"));
                    Self::send_status(incoming, done_summary).await;
                } else {
                    self.emit_log(format!(
                        "Done in {step} step(s) [{usage_tail}]: {done_summary}"
                    ));
                    Self::send_status(incoming, &format!("{done_summary} · {usage_tail}")).await;
                }
                if let Some(text) = final_text {
                    let brief: String = text.chars().take(160).collect();
                    record_goal_lesson(goal_stats, format!("完成要点：{brief}"));
                }
                update_goal_stats(goal_stats, |s| s.summary = done_summary.to_owned());
                return Ok(());
            }

            let delay_ms = self.llm_cfg.effective_step_delay_ms();
            if (max_steps == 0 || step < max_steps) && delay_ms > 0 {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        Self::send_release(incoming, goal_id).await;
                        return Ok(());
                    }
                    _ = sleep(Duration::from_millis(delay_ms)) => {}
                }
            }
        }
    }
}

enum GoalOutcome {
    Finished(Result<()>),
    Cancelled,
    EmergencyStop,
    UserStopped,
    Preempted(String),
    ChannelClosed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SteerAction {
    Stop,
    Pause,
    Resume,
    NewGoal(String),
    Steer(String),
}

/// Classify a user steering message (trimmed, case-insensitive for English keywords).
fn classify_steer_text(text: &str) -> SteerAction {
    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();
    match lower.as_str() {
        "stop" | "停" | "停止" | "取消" | "/stop" => SteerAction::Stop,
        "pause" | "/pause" | "暂停" | "先暂停" | "先停一下" => SteerAction::Pause,
        "resume" | "/resume" | "继续" | "恢复" | "接着干" => SteerAction::Resume,
        _ => {
            if let Some(fresh) = trimmed
                .strip_prefix("/new ")
                .or_else(|| trimmed.strip_prefix("新任务 "))
            {
                SteerAction::NewGoal(fresh.trim().to_owned())
            } else {
                SteerAction::Steer(trimmed.to_owned())
            }
        }
    }
}

async fn pump_outgoing(
    mut outgoing: mpsc::Receiver<Packet>,
    frame_buffer: Arc<LiveFrameBuffer>,
    frame_ready_tx: watch::Sender<bool>,
    goal_tx: mpsc::UnboundedSender<String>,
    ack_tx: mpsc::UnboundedSender<Value>,
    dynamic_context: Arc<Mutex<String>>,
) -> Result<()> {
    while let Some(packet) = outgoing.recv().await {
        match packet {
            Packet::Frame(frame, delivery) => {
                frame_buffer.push(frame);
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?;
                if !*frame_ready_tx.borrow() {
                    frame_ready_tx.send_replace(true);
                }
            }
            Packet::Json(msg) => {
                if msg["kind"].as_str() != Some("dc_send") {
                    continue;
                }
                let event = &msg["event"];
                match event["type"].as_str().unwrap_or_default() {
                    "input.text.append" => {
                        if let Some(raw_text) = event["text"].as_str() {
                            let text = raw_text.trim();
                            if text.is_empty() {
                                continue;
                            }
                            if let Some(updated) = parse_session_context_update(text) {
                                if let Ok(mut guard) = dynamic_context.lock() {
                                    *guard = updated;
                                }
                            } else {
                                let _ = goal_tx.send(text.to_owned());
                            }
                        }
                    }
                    "computer.command.results" => {
                        let _ = ack_tx.send(event.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn parse_session_context_update(text: &str) -> Option<String> {
    if !text.starts_with("[Updated session context") {
        return None;
    }
    if text.contains("cleared — no extra session notes") {
        return Some(String::new());
    }
    let body = text
        .split_once("]:")
        .map(|(_, rest)| rest.trim())
        .unwrap_or_default();
    Some(body.to_owned())
}

async fn wait_for_command_results(
    ack_rx: &mut mpsc::UnboundedReceiver<Value>,
    expected_ids: &[String],
    cancel: &CancellationToken,
) -> Result<HashMap<String, bool>> {
    ensure!(!expected_ids.is_empty(), "No expected command IDs");
    let mut outcomes = HashMap::with_capacity(expected_ids.len());
    let deadline = tokio::time::Instant::now() + COMMAND_ACK_TIMEOUT;

    while outcomes.len() < expected_ids.len() {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!("Cancelled while waiting for command execution results")),
            res = tokio::time::timeout_at(deadline, ack_rx.recv()) => res
                .context("Timed out waiting for command execution results")?
                .context("Session closed while waiting for command results")?,
        };
        if let Some(results) = event["results"].as_array() {
            for item in results {
                if let Some(id) = item["command_id"].as_str()
                    && expected_ids.iter().any(|e| e == id)
                {
                    let ok = item["status"].as_str() == Some("succeeded");
                    outcomes.insert(id.to_owned(), ok);
                }
            }
        }
    }
    Ok(outcomes)
}

/// Output of translating & policy-filtering a parsed [`AgentTurn`].
#[derive(Debug, Default)]
pub(crate) struct PreparedTurnBatch {
    pub commands: Vec<Value>,
    pub notes: Vec<String>,
}

/// Apply `AgentMode` (`Drive` / `Guide` / `DryRun`) and dangerous-action guardrails to a list of
/// protocol commands (shared between Level 1 instant commands and LLM/UIA/Grounder turns).
pub(crate) fn apply_command_policy(
    raw_commands: Vec<Value>,
    hint: &str,
    screen: Screen,
    llm_cfg: &LlmConfig,
    step_index: usize,
) -> PreparedTurnBatch {
    apply_command_policy_with_context(raw_commands, hint, screen, llm_cfg, step_index, None)
}

pub(crate) fn apply_command_policy_with_context(
    raw_commands: Vec<Value>,
    hint: &str,
    screen: Screen,
    llm_cfg: &LlmConfig,
    step_index: usize,
    focus: Option<&crate::llm::safety::FocusedInputContext>,
) -> PreparedTurnBatch {
    let mut batch = PreparedTurnBatch::default();
    let mut preview_counter = 0usize;

    for cmd in raw_commands {
        let kind = cmd["type"].as_str().unwrap_or("unknown");
        let acting = is_acting_command(&cmd);

        match llm_cfg.agent_mode {
            AgentMode::Guide => {
                if acting {
                    batch
                        .notes
                        .push(format!("Guide mode blocked acting command: {kind}"));
                    continue;
                }
                if !screen.ink && (kind == "computer.ink" || kind.starts_with("annotations.")) {
                    continue;
                }
                batch.commands.push(cmd);
            }
            AgentMode::DryRun => {
                if acting {
                    preview_counter += 1;
                    let tag_step = (step_index.saturating_sub(1)) * 10 + preview_counter;
                    if screen.ink {
                        batch.commands.extend(build_dry_run_preview(&cmd, tag_step));
                    }
                    batch.notes.push(format!(
                        "Dry-run previewed acting command without executing: {kind}"
                    ));
                } else if screen.ink
                    || (kind != "computer.ink" && !kind.starts_with("annotations."))
                {
                    batch.commands.push(cmd);
                }
            }
            AgentMode::Drive => {
                if !screen.ink && (kind == "computer.ink" || kind.starts_with("annotations.")) {
                    continue;
                }
                let danger = if acting && llm_cfg.confirm_dangerous {
                    check_dangerous_with_options(&cmd, hint, !llm_cfg.realtime_game_mode)
                } else {
                    None
                };
                if let Some((title, detail)) = danger {
                    batch
                        .notes
                        .push(format!("Dangerous action requires confirmation: {title}"));
                    batch.commands.push(json!({
                        "type": "computer.confirm", "title": title, "detail": detail, "high_risk": true,
                    }));
                } else if acting
                    && let Some(fctx) = focus
                    && let Some((title, detail)) =
                        crate::llm::safety::enter_send_confirmation(&cmd, fctx)
                {
                    batch.notes.push(format!(
                        "Input-box Enter send requires confirmation: {title}"
                    ));
                    batch.commands.push(json!({
                        "type": "computer.confirm", "title": title, "detail": detail, "high_risk": false,
                    }));
                }
                batch.commands.push(cmd);
            }
        }
    }

    batch
}

/// Translate `turn.actions` into wire commands and apply `AgentMode` (`Drive` / `Guide` / `DryRun`)
/// plus dangerous-action confirmation guardrails.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn prepare_turn_commands(
    turn: &AgentTurn,
    screen: Screen,
    scale_x: f64,
    scale_y: f64,
    llm_cfg: &LlmConfig,
    step_index: usize,
) -> PreparedTurnBatch {
    let hint = format!(
        "{} {} {}",
        turn.thought,
        turn.status,
        turn.summary.as_deref().unwrap_or_default()
    );
    let mut raw_commands = Vec::new();
    for action in &turn.actions {
        raw_commands.extend(translate_action(action, screen, scale_x, scale_y));
    }
    apply_command_policy(raw_commands, &hint, screen, llm_cfg, step_index)
}

fn is_sensitive_foreground(snap: &win_uia::ForegroundUiSnapshot) -> bool {
    snap.is_sensitive_app || crate::policy::is_extra_sensitive_process(&snap.process_name)
}

fn clamp_sensitive_rects(
    raw: &[(i32, i32, i32, i32)],
    screen_w: u32,
    screen_h: u32,
) -> Vec<(u32, u32, u32, u32)> {
    if raw.is_empty() || screen_w == 0 || screen_h == 0 {
        return Vec::new();
    }
    let max_w = i32::try_from(screen_w).unwrap_or(i32::MAX);
    let max_h = i32::try_from(screen_h).unwrap_or(i32::MAX);
    raw.iter()
        .filter_map(|&(l, t, r, b)| {
            let x1 = l.clamp(0, max_w) as u32;
            let y1 = t.clamp(0, max_h) as u32;
            let x2 = r.clamp(0, max_w) as u32;
            let y2 = b.clamp(0, max_h) as u32;
            (x2 > x1 && y2 > y1).then_some((x1, y1, x2, y2))
        })
        .collect()
}

fn scale_uia_snapshot(
    snap: &win_uia::ForegroundUiSnapshot,
    scale_x: f64,
    scale_y: f64,
) -> win_uia::ForegroundUiSnapshot {
    if (scale_x - 1.0).abs() < 1e-6 && (scale_y - 1.0).abs() < 1e-6 {
        return snap.clone();
    }
    let sx = if scale_x.is_finite() && scale_x > 0.0 {
        scale_x
    } else {
        1.0
    };
    let sy = if scale_y.is_finite() && scale_y > 0.0 {
        scale_y
    } else {
        1.0
    };
    let elements = snap
        .elements
        .iter()
        .map(|el| win_uia::UiElementSummary {
            index: el.index,
            control_type: el.control_type.clone(),
            name: el.name.clone(),
            x: (f64::from(el.x) / sx).round() as i32,
            y: (f64::from(el.y) / sy).round() as i32,
            w: (f64::from(el.w) / sx).round().max(1.0) as i32,
            h: (f64::from(el.h) / sy).round().max(1.0) as i32,
            center_x: (f64::from(el.center_x) / sx).round() as i32,
            center_y: (f64::from(el.center_y) / sy).round() as i32,
            enabled: el.enabled,
            focused: el.focused,
            multiline: el.multiline,
        })
        .collect();
    let sensitive_rects = snap
        .sensitive_rects
        .iter()
        .map(|&(l, t, r, b)| {
            (
                (f64::from(l) / sx).floor() as i32,
                (f64::from(t) / sy).floor() as i32,
                (f64::from(r) / sx).ceil() as i32,
                (f64::from(b) / sy).ceil() as i32,
            )
        })
        .collect();
    win_uia::ForegroundUiSnapshot {
        window_title: snap.window_title.clone(),
        process_name: snap.process_name.clone(),
        elements,
        sensitive_rects,
        is_sensitive_app: snap.is_sensitive_app,
    }
}

fn is_free_local_preset(preset: &str, base_url: &str) -> bool {
    is_loopback_url(base_url)
        && matches!(
            preset.trim().to_ascii_lowercase().as_str(),
            "ollama" | "lmstudio"
        )
}

const MAX_REPEAT_ACTION_STREAK: u32 = 6;
const MAX_REPEAT_LAUNCH_STREAK: u32 = 4;
const MAX_REFUSED_TURNS: u32 = 3;

#[derive(Default, Debug)]
struct ActionLoopGuard {
    last_signature: Option<String>,
    repeat_streak: u32,
    last_launch: Option<String>,
    launch_streak: u32,
    refused_turns: u32,
}

fn action_signature(cmd: &Value) -> Option<String> {
    let kind = cmd["type"].as_str()?;
    match kind {
        "computer.click" => {
            let x = cmd["x"].as_i64().unwrap_or_default() / 8;
            let y = cmd["y"].as_i64().unwrap_or_default() / 8;
            Some(format!("click:{x},{y}"))
        }
        "computer.scroll" => {
            let x = cmd["x"].as_i64().unwrap_or_default() / 8;
            let y = cmd["y"].as_i64().unwrap_or_default() / 8;
            let dir = cmd["direction"].as_str().unwrap_or("");
            let amt = cmd["amount"]
                .as_i64()
                .or_else(|| cmd["delta"].as_i64())
                .unwrap_or(0);
            Some(format!("scroll:{x},{y}:{dir}:{amt}"))
        }
        "computer.open" => {
            let t = ["target", "path", "url", "name"]
                .iter()
                .find_map(|k| cmd[k].as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            Some(format!("open:{t}"))
        }
        "computer.hotkey" => {
            let keys: Vec<&str> = cmd["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            Some(format!("hotkey:{}", keys.join("+").to_ascii_lowercase()))
        }
        "computer.press" => {
            let k = cmd["key"]
                .as_str()
                .or_else(|| cmd["character"].as_str())
                .unwrap_or("");
            Some(format!("press:{}", k.to_ascii_lowercase()))
        }
        "computer.text" => {
            let t = cmd["text"].as_str().unwrap_or("");
            let nl = if t.contains('\n') { 'n' } else { 's' };
            Some(format!("text:{}:{nl}", t.chars().count() / 5))
        }
        _ => None,
    }
}

impl ActionLoopGuard {
    fn check_plan(&mut self, commands: &[Value]) -> Option<String> {
        let launches: Vec<String> = commands
            .iter()
            .filter(|c| c["type"].as_str() == Some("computer.open"))
            .filter_map(action_signature)
            .collect();
        if launches.len() == 1 && self.last_launch.as_deref() == Some(launches[0].as_str()) {
            self.launch_streak += 1;
        } else if launches.len() == 1 {
            self.launch_streak = 1;
            self.last_launch = launches.first().cloned();
        } else {
            self.launch_streak = 0;
            self.last_launch = None;
        }
        if self.launch_streak >= MAX_REPEAT_LAUNCH_STREAK {
            return Some(format!(
                "▲ 已拦截重复操作 · 连续 {} 次相同操作",
                self.launch_streak
            ));
        }
        let sigs: Vec<String> = commands
            .iter()
            .filter(|c| is_acting_command(c))
            .filter_map(action_signature)
            .collect();
        let batch_sig = if sigs.is_empty() {
            None
        } else {
            Some(sigs.join("|"))
        };
        if batch_sig.is_some() && batch_sig == self.last_signature {
            self.repeat_streak += 1;
        } else {
            self.repeat_streak = if batch_sig.is_some() { 1 } else { 0 };
            self.last_signature = batch_sig;
        }
        if self.repeat_streak >= MAX_REPEAT_ACTION_STREAK {
            return Some(format!(
                "▲ 已拦截重复操作 · 连续 {} 次相同操作",
                self.repeat_streak
            ));
        }
        None
    }

    fn record_outcome(&mut self, had_acting: bool, all_acting_failed: bool) -> bool {
        if had_acting && all_acting_failed {
            self.refused_turns += 1;
        } else {
            self.refused_turns = 0;
        }
        self.refused_turns >= MAX_REFUSED_TURNS
    }
}

/// Tracks commands whose execution acknowledgement timed out ("may have sent").
/// Until a subsequent send-class command is re-confirmed, protection stays armed.
#[derive(Default, Debug)]
struct NoAckTracker {
    may_have_sent: bool,
}

fn is_send_class_command(cmd: &Value, hint: &str) -> bool {
    match cmd["type"].as_str().unwrap_or_default() {
        "computer.press" => {
            matches!(
                cmd["key"]
                    .as_str()
                    .or_else(|| cmd["character"].as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "enter" | "return"
            )
        }
        "computer.text" => cmd["text"]
            .as_str()
            .is_some_and(|t| t.contains('\n') || t.contains('\r')),
        "computer.hotkey" => cmd["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "enter" | "return")),
        "computer.click" => {
            let h = hint.to_ascii_lowercase();
            h.contains("发送") || h.contains("send")
        }
        _ => false,
    }
}

impl NoAckTracker {
    fn record_missing_ack(&mut self) {
        self.may_have_sent = true;
    }

    fn consume_confirmation_if_needed(
        &mut self,
        commands: &[Value],
        hint: &str,
    ) -> Option<(String, String)> {
        if !self.may_have_sent || !commands.iter().any(|c| is_send_class_command(c, hint)) {
            return None;
        }
        self.may_have_sent = false;
        Some((
            "发送保护：上次发送未收到回执".to_owned(),
            "上一轮指令执行超时未收到回执（可能已发送）。为避免重复发送，请确认是否再次发送。"
                .to_owned(),
        ))
    }
}

fn should_trip_stale_circuit(stale_acting_streak: u32) -> bool {
    stale_acting_streak >= MAX_STALE_ACTING_STREAK
}

fn should_trip_budget_circuit(total_cost_usd: f64, max_budget_usd: Option<f64>) -> bool {
    max_budget_usd.is_some_and(|limit| limit.is_finite() && limit > 0.0 && total_cost_usd >= limit)
}

fn format_usage_summary(usage: LlmUsage, cost_usd: f64) -> String {
    if usage.is_empty() {
        return String::new();
    }
    if usage.cached_tokens > 0 {
        format!(
            "{} tok (in:{}/out:{}/cached:{}, ~${cost_usd:.4})",
            usage.total_tokens(),
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.cached_tokens
        )
    } else {
        format!(
            "{} tok (in:{}/out:{}, ~${cost_usd:.4})",
            usage.total_tokens(),
            usage.prompt_tokens,
            usage.completion_tokens
        )
    }
}

fn trim_history(history: &mut Vec<LlmMessage>, max_messages: usize) {
    if max_messages == 0 {
        history.clear();
        return;
    }
    if history.len() > max_messages {
        let drain_count = history.len() - max_messages;
        history.drain(..drain_count);
    }
    // Always discard leading non-user messages so step 7+ never sends an assistant turn
    // at index 0 to Anthropic Messages or Gemini generateContent (HTTP 400).
    while history
        .first()
        .is_some_and(|m| !m.role.trim().eq_ignore_ascii_case("user"))
    {
        history.remove(0);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn classify_steer_text_matches_pause_resume_stop_and_new_goal() {
        for word in [
            "pause",
            "/pause",
            "暂停",
            "先暂停",
            "先停一下",
            "  PAUSE  ",
            " /Pause ",
        ] {
            assert_eq!(
                classify_steer_text(word),
                SteerAction::Pause,
                "word: {word}"
            );
        }
        for word in [
            "resume",
            "/resume",
            "继续",
            "恢复",
            "接着干",
            " RESUME ",
            "/Resume",
        ] {
            assert_eq!(
                classify_steer_text(word),
                SteerAction::Resume,
                "word: {word}"
            );
        }
        for word in ["stop", "/stop", "停", "停止", "取消", " STOP ", "/STOP"] {
            assert_eq!(classify_steer_text(word), SteerAction::Stop, "word: {word}");
        }
        assert_eq!(
            classify_steer_text("  /new  打开浏览器  "),
            SteerAction::NewGoal("打开浏览器".to_owned())
        );
        assert_eq!(
            classify_steer_text("新任务 整理桌面"),
            SteerAction::NewGoal("整理桌面".to_owned())
        );
        assert_eq!(
            classify_steer_text("  点击左边按钮  "),
            SteerAction::Steer("点击左边按钮".to_owned())
        );
        // Non-exact substrings must remain ordinary steering text, not commands.
        assert_eq!(
            classify_steer_text("继续往下滚动"),
            SteerAction::Steer("继续往下滚动".to_owned())
        );
        assert_eq!(
            classify_steer_text("不要暂停"),
            SteerAction::Steer("不要暂停".to_owned())
        );
    }

    #[tokio::test]
    async fn wait_for_command_results_aborts_on_cancel_immediately() {
        let cancel = CancellationToken::new();
        let (_keep_tx, mut rx) = mpsc::unbounded_channel::<Value>();
        cancel.cancel();
        let ids = vec!["cmd1".to_owned()];
        let result = tokio::time::timeout(
            Duration::from_millis(200),
            wait_for_command_results(&mut rx, &ids, &cancel),
        )
        .await
        .expect("cancelled wait must not block for 90s");
        assert!(result.is_err());
    }

    #[test]
    fn no_ack_send_requires_reconfirm_next_send_but_not_plain_click() {
        let mut t = NoAckTracker::default();
        assert!(t.consume_confirmation_if_needed(&[], "发送").is_none());
        t.record_missing_ack();
        // Plain click is not a send-class command: must not trigger, and keeps protection armed.
        let plain_click = vec![serde_json::json!({"type":"computer.click","x":10,"y":10})];
        assert!(
            t.consume_confirmation_if_needed(&plain_click, "点击左侧菜单")
                .is_none()
        );
        assert!(t.may_have_sent);
        // Next send-class click requires re-confirmation once.
        let send_click = vec![serde_json::json!({"type":"computer.click","x":500,"y":700})];
        let c = t
            .consume_confirmation_if_needed(&send_click, "点击发送按钮")
            .expect("send after no-ack must confirm");
        assert!(c.0.contains("未收到回执"));
        assert!(!t.may_have_sent);
        assert!(
            t.consume_confirmation_if_needed(&send_click, "点击发送按钮")
                .is_none()
        );
        // Enter key also counts as send-class.
        t.record_missing_ack();
        let enter = vec![serde_json::json!({"type":"computer.press","key":"enter"})];
        assert!(t.consume_confirmation_if_needed(&enter, "继续").is_some());
    }

    #[test]
    fn action_loop_guard_trips_despite_coordinate_jitter() {
        let mut g = ActionLoopGuard::default();
        let click = vec![serde_json::json!({"type":"computer.click","x":101,"y":103})];
        for i in 1..MAX_REPEAT_ACTION_STREAK {
            assert!(g.check_plan(&click).is_none(), "must not trip at {i}");
        }
        let jittered = vec![serde_json::json!({"type":"computer.click","x":102,"y":102})];
        let msg = g
            .check_plan(&jittered)
            .expect("6th identical click must trip");
        assert!(msg.contains("已拦截重复操作"), "got: {msg}");
        let other = vec![serde_json::json!({"type":"computer.click","x":400,"y":400})];
        assert!(g.check_plan(&other).is_none());
        assert!(g.check_plan(&click).is_none());
    }

    #[test]
    fn action_loop_guard_launch_repeat_and_all_refused_streak() {
        let mut g = ActionLoopGuard::default();
        let open = vec![serde_json::json!({"type":"computer.open","target":"notepad.exe"})];
        for _ in 0..(MAX_REPEAT_LAUNCH_STREAK - 1) {
            assert!(g.check_plan(&open).is_none());
        }
        assert!(
            g.check_plan(&open).is_some(),
            "repeated launch of same app must trip"
        );
        let mut g2 = ActionLoopGuard::default();
        assert!(!g2.record_outcome(true, true));
        assert!(!g2.record_outcome(true, true));
        assert!(g2.record_outcome(true, true));
        let mut g3 = ActionLoopGuard::default();
        assert!(!g3.record_outcome(true, true));
        assert!(
            !g3.record_outcome(true, false),
            "success resets refused streak"
        );
        assert!(!g3.record_outcome(true, true));
    }

    #[test]
    fn policy_injects_amber_enter_confirm_in_chat_and_exempts_multiline() {
        use crate::llm::safety::FocusedInputContext;
        let cfg = LlmConfig {
            agent_mode: AgentMode::Drive,
            ..Default::default()
        };
        let screen = Screen {
            width: 1920,
            height: 1080,
            ink: true,
        };
        let chat = FocusedInputContext {
            control_type: "Edit".into(),
            name: "聊天".into(),
            process_name: "chat.exe".into(),
            multiline: false,
        };
        let doc = FocusedInputContext {
            control_type: "Edit".into(),
            name: "文档".into(),
            process_name: "notepad.exe".into(),
            multiline: true,
        };
        let cmds = vec![serde_json::json!({"type":"computer.press","key":"enter"})];
        let b1 =
            apply_command_policy_with_context(cmds.clone(), "继续", screen, &cfg, 1, Some(&chat));
        let confirm = b1
            .commands
            .iter()
            .find(|c| c["type"] == "computer.confirm")
            .expect("chat enter must confirm");
        assert_eq!(
            confirm["high_risk"],
            serde_json::Value::Bool(false),
            "Enter confirm must use amber normal level"
        );
        let b2 = apply_command_policy_with_context(cmds, "换行", screen, &cfg, 1, Some(&doc));
        assert!(
            !b2.commands.iter().any(|c| c["type"] == "computer.confirm"),
            "multiline enter must not confirm"
        );
    }

    use super::*;
    use crate::llm::prompt::AgentAction;

    const SCREEN: Screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };

    #[test]
    fn guide_mode_hard_blocks_all_acting_commands_and_keeps_ink() {
        let cfg = LlmConfig {
            agent_mode: AgentMode::Guide,
            ..LlmConfig::default()
        };
        let turn = AgentTurn {
            thought: "click and highlight".into(),
            status: "Guiding".into(),
            reply: Some("See box".into()),
            actions: vec![
                AgentAction::Click {
                    x: 100.0,
                    y: 200.0,
                    button: "left".into(),
                    count: 1,
                },
                AgentAction::Text {
                    text: "should not type".into(),
                },
                AgentAction::InkBox {
                    x: 80.0,
                    y: 180.0,
                    w: 120.0,
                    h: 40.0,
                    color: "cyan".into(),
                    label: Some("Here".into()),
                },
            ],
            done: true,
            summary: None,
        };
        let batch = prepare_turn_commands(&turn, SCREEN, 1.0, 1.0, &cfg, 1);
        assert!(batch.commands.iter().all(|c| !is_acting_command(c)));
        assert!(batch.commands.iter().any(|c| c["type"] == "computer.ink"));
        assert!(batch.notes.iter().any(|n| n.contains("Guide mode blocked")));
    }

    #[test]
    fn dry_run_mode_converts_clicks_to_orange_previews() {
        let cfg = LlmConfig {
            agent_mode: AgentMode::DryRun,
            ..LlmConfig::default()
        };
        let turn = AgentTurn {
            thought: "preview click".into(),
            status: String::new(),
            reply: None,
            actions: vec![AgentAction::Click {
                x: 310.0,
                y: 360.0,
                button: "left".into(),
                count: 1,
            }],
            done: true,
            summary: None,
        };
        let batch = prepare_turn_commands(&turn, SCREEN, 1.0, 1.0, &cfg, 1);
        assert!(!batch.commands.is_empty());
        assert!(batch.commands.iter().all(|c| !is_acting_command(c)));
        assert!(batch.commands.iter().all(|c| c["type"] == "computer.ink"));
        assert!(batch.commands.iter().all(|c| c["color"] == "orange"));
    }

    #[test]
    fn drive_mode_injects_confirm_before_dangerous_command() {
        let mut cfg = LlmConfig {
            agent_mode: AgentMode::Drive,
            confirm_dangerous: true,
            ..LlmConfig::default()
        };
        let turn = AgentTurn {
            thought: "close window".into(),
            status: String::new(),
            reply: None,
            actions: vec![AgentAction::Hotkey {
                keys: vec!["alt".into(), "f4".into()],
                name: None,
            }],
            done: false,
            summary: None,
        };
        let batch = prepare_turn_commands(&turn, SCREEN, 1.0, 1.0, &cfg, 1);
        assert_eq!(batch.commands.len(), 2);
        assert_eq!(batch.commands[0]["type"], "computer.confirm");
        assert_eq!(batch.commands[1]["type"], "computer.hotkey");

        // When confirm_dangerous is disabled, no confirm is injected.
        cfg.confirm_dangerous = false;
        let batch_no_confirm = prepare_turn_commands(&turn, SCREEN, 1.0, 1.0, &cfg, 1);
        assert_eq!(batch_no_confirm.commands.len(), 1);
        assert_eq!(batch_no_confirm.commands[0]["type"], "computer.hotkey");
    }

    #[test]
    fn uia_snapshot_scales_into_sent_image_coordinates() {
        let snap = win_uia::ForegroundUiSnapshot {
            window_title: "Notepad".into(),
            process_name: "notepad.exe".into(),
            elements: vec![win_uia::UiElementSummary {
                focused: false,
                multiline: false,
                index: 1,
                control_type: "Button".into(),
                name: "Save".into(),
                x: 200,
                y: 100,
                w: 80,
                h: 40,
                center_x: 240,
                center_y: 120,
                enabled: true,
            }],
            sensitive_rects: vec![(100, 200, 300, 260)],
            is_sensitive_app: false,
        };
        let scaled = scale_uia_snapshot(&snap, 2.0, 2.0);
        assert_eq!(scaled.elements[0].x, 100);
        assert_eq!(scaled.elements[0].y, 50);
        assert_eq!(scaled.elements[0].w, 40);
        assert_eq!(scaled.elements[0].h, 20);
        assert_eq!(scaled.elements[0].center_x, 120);
        assert_eq!(scaled.elements[0].center_y, 60);
        assert_eq!(scaled.sensitive_rects, vec![(50, 100, 150, 130)]);
        assert!(!scaled.is_sensitive_app);
    }

    #[test]
    fn clamp_sensitive_rects_handles_negative_overflow_and_inverted_bounds() {
        let raw = vec![
            (-40, -10, 120, 80),    // 部分超出左上边界 -> clamp 到 (0, 0, 120, 80)
            (1000, 600, 1500, 900), // 部分超出右下边界 -> clamp 到 (1000, 600, 1280, 720)
            (-100, -50, -10, -5),   // 完全在屏幕外（负值）-> 丢弃
            (300, 300, 300, 400),   // 零宽 -> 丢弃
            (400, 400, 350, 450),   // 倒置 -> 丢弃
            (1300, 100, 1400, 200), // 完全在右侧屏幕外 -> 丢弃
        ];
        let clamped = clamp_sensitive_rects(&raw, 1280, 720);
        assert_eq!(clamped, vec![(0, 0, 120, 80), (1000, 600, 1280, 720)]);
    }

    #[test]
    fn build_task_record_captures_stats_and_persists_to_temp_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history.jsonl");
        let cfg = LlmConfig {
            model: "gpt-4o".into(),
            agent_mode: AgentMode::Drive,
            ..LlmConfig::default()
        };
        let stats = GoalStats {
            steps: 3,
            input_tokens: 1500,
            output_tokens: 320,
            estimated_cost_usd: 0.00695,
            summary: "点击确认按钮成功".into(),
            stopped_early: false,
            ..GoalStats::default()
        };
        let rec = build_task_record(
            "点击确认按钮",
            &cfg,
            TaskOutcome::Completed,
            &stats,
            2450,
            None,
            "任务已完成",
        );
        crate::history::record_task_to_path(&path, rec);

        let loaded = crate::history::load_recent_from_path(&path, 5);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].goal, "点击确认按钮");
        assert_eq!(loaded[0].model, "gpt-4o");
        assert_eq!(loaded[0].mode, "Drive");
        assert_eq!(loaded[0].outcome, TaskOutcome::Completed);
        assert_eq!(loaded[0].steps, 3);
        assert_eq!(loaded[0].input_tokens, 1500);
        assert_eq!(loaded[0].output_tokens, 320);
        assert_eq!(loaded[0].duration_ms, 2450);
        assert_eq!(loaded[0].summary, "点击确认按钮成功");
        Ok(())
    }

    #[tokio::test]
    async fn sandbox_e2e_runs_vision_turn_executes_commands_and_exits_cleanly() -> Result<()> {
        use axum::{Router, extract::State, routing::post};
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let saw_image = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(
                    |State((calls, saw_image)): State<(
                        Arc<AtomicUsize>,
                        Arc<std::sync::atomic::AtomicBool>,
                    )>,
                     body: axum::Json<Value>| async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if body.to_string().contains("data:image/jpeg;base64,") {
                            saw_image.store(true, Ordering::SeqCst);
                        }
                        let content = if n == 0 {
                            json!({
                                "thought": "Click target and highlight it",
                                "status": "Clicking button",
                                "actions": [
                                    {"type": "click", "x": 310, "y": 360},
                                    {"type": "ink_box", "x": 160, "y": 290, "w": 300, "h": 140, "color": "cyan", "label": "Step 1"}
                                ],
                                "done": true,
                                "summary": "Clicked target button"
                            })
                            .to_string()
                        } else {
                            json!({"done": true, "reply": "All done"}).to_string()
                        };
                        axum::Json(json!({
                            "choices": [{"message": {"content": content}}]
                        }))
                    },
                ),
            )
            .with_state((calls.clone(), saw_image.clone()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = Options::parse_from([
            "freefall",
            "--mode",
            "sandbox",
            "--prompt",
            "Click the first button",
            "--timeout",
            "15",
        ]);
        let llm = LlmConfig {
            base_url: format!("http://{addr}/v1"),
            model: "mock-vl".into(),
            api_key: concat!("mock-", "key-e2e").into(),
            max_steps: 3,
            step_delay_ms: 10,
            ..LlmConfig::default()
        };
        opts.with_llm_config(llm, crate::llm::SttConfig::default());

        let backend = Backend::open(&opts).await?;
        let trace = Trace::default();
        run(&opts, backend, trace).await?;

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(saw_image.load(Ordering::SeqCst));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn instant_command_executes_with_zero_llm_http_calls_in_sandbox() -> Result<()> {
        use axum::{Router, extract::State, routing::post};
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(calls): State<Arc<AtomicUsize>>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "choices": [{"message": {"content": r#"{"done":true}"#}}]
                    }))
                }),
            )
            .with_state(calls.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Clear ink instant command in Drive mode -> 0 HTTP requests.
        {
            let mut opts = Options::parse_from([
                "freefall",
                "--mode",
                "sandbox",
                "--prompt",
                "清空画布",
                "--timeout",
                "15",
            ]);
            let llm = LlmConfig {
                base_url: format!("http://{addr}/v1"),
                model: "mock-vl".into(),
                api_key: concat!("mock-", "instant").into(),
                instant_commands: true,
                ..LlmConfig::default()
            };
            opts.with_llm_config(llm, crate::llm::SttConfig::default());
            let backend = Backend::open(&opts).await?;
            run(&opts, backend, Trace::default()).await?;
        }

        // 2. Shortcut instant command in DryRun mode -> orange ink preview, 0 HTTP requests.
        {
            let mut opts = Options::parse_from([
                "freefall",
                "--mode",
                "sandbox",
                "--prompt",
                "复制",
                "--timeout",
                "15",
            ]);
            let llm = LlmConfig {
                base_url: format!("http://{addr}/v1"),
                model: "mock-vl".into(),
                api_key: concat!("mock-", "instant").into(),
                agent_mode: AgentMode::DryRun,
                instant_commands: true,
                ..LlmConfig::default()
            };
            opts.with_llm_config(llm, crate::llm::SttConfig::default());
            let backend = Backend::open(&opts).await?;
            run(&opts, backend, Trace::default()).await?;
        }

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn dual_model_point_action_calls_planner_and_grounder_in_sandbox() -> Result<()> {
        use axum::{Router, extract::State, routing::post};
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let planner_calls = Arc::new(AtomicUsize::new(0));
        let grounder_calls = Arc::new(AtomicUsize::new(0));

        let app = Router::new()
            .route(
                "/planner/chat/completions",
                post(|State((p, _g)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>| async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    let content = json!({
                        "thought": "Delegate clicking the green button to the visual grounder",
                        "status": "Locating confirm button",
                        "actions": [
                            {"type": "point", "target": "确认按钮"}
                        ],
                        "done": true,
                        "summary": "Clicked confirm button via grounder"
                    })
                    .to_string();
                    axum::Json(json!({
                        "choices": [{"message": {"content": content}}]
                    }))
                }),
            )
            .route(
                "/grounder/chat/completions",
                post(
                    |State((_p, g)): State<(Arc<AtomicUsize>, Arc<AtomicUsize>)>,
                     body: axum::Json<Value>| async move {
                        g.fetch_add(1, Ordering::SeqCst);
                        assert!(body.0.to_string().contains("确认按钮"));
                        axum::Json(json!({
                            "choices": [{"message": {"content": r#"{"found":true,"x":310,"y":360}"#}}]
                        }))
                    },
                ),
            )
            .with_state((planner_calls.clone(), grounder_calls.clone()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = Options::parse_from([
            "freefall",
            "--mode",
            "sandbox",
            "--prompt",
            "点击确认按钮",
            "--timeout",
            "15",
        ]);
        let llm = LlmConfig {
            base_url: format!("http://{addr}/planner"),
            model: "mock-planner".into(),
            api_key: concat!("mock-", "planner").into(),
            max_steps: 2,
            step_delay_ms: 10,
            grounder: Some(crate::llm::GrounderConfig {
                enabled: true,
                provider: crate::llm::LlmProviderKind::OpenAiCompatible,
                preset: "custom".into(),
                base_url: format!("http://{addr}/grounder"),
                model: "mock-grounder".into(),
                api_key: String::new(),
                api_key_env: String::new(),
            }),
            ..LlmConfig::default()
        };
        opts.with_llm_config(llm, crate::llm::SttConfig::default());

        let backend = Backend::open(&opts).await?;
        run(&opts, backend, Trace::default()).await?;

        assert_eq!(planner_calls.load(Ordering::SeqCst), 1);
        assert_eq!(grounder_calls.load(Ordering::SeqCst), 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn trim_history_always_starts_with_user_across_step_7_rollover() {
        let mut history = Vec::new();
        for step in 1..=15 {
            history.push(LlmMessage {
                role: "user".into(),
                text: format!("step {step} user"),
                image_jpeg_b64: None,
            });
            trim_history(&mut history, MAX_HISTORY_MESSAGES);
            assert!(!history.is_empty(), "step {step} emptied history");
            assert!(
                history.len() <= MAX_HISTORY_MESSAGES,
                "step {step} exceeded max: {}",
                history.len()
            );
            assert_eq!(
                history[0].role, "user",
                "step {step} left leading non-user role: {:?}",
                history[0].role
            );
            history.push(LlmMessage {
                role: "assistant".into(),
                text: format!("step {step} assistant"),
                image_jpeg_b64: None,
            });
        }
    }

    #[test]
    fn stale_and_budget_circuit_breakers_trip_at_thresholds() {
        assert!(!should_trip_stale_circuit(0));
        assert!(!should_trip_stale_circuit(4));
        assert!(should_trip_stale_circuit(5));
        assert!(should_trip_stale_circuit(6));

        assert!(!should_trip_budget_circuit(10.0, None));
        assert!(!should_trip_budget_circuit(0.49, Some(0.50)));
        assert!(should_trip_budget_circuit(0.50, Some(0.50)));
        assert!(should_trip_budget_circuit(0.51, Some(0.50)));

        let usage = LlmUsage {
            prompt_tokens: 1000,
            completion_tokens: 200,
            cached_tokens: 400,
        };
        let summary = format_usage_summary(usage, 0.0123);
        assert!(summary.contains("1200 tok"), "{summary}");
        assert!(summary.contains("cached:400"), "{summary}");
        assert!(summary.contains("$0.0123"), "{summary}");
    }

    #[tokio::test]
    async fn sandbox_budget_circuit_breaker_stops_after_spending_limit() -> Result<()> {
        use axum::{Router, extract::State, routing::post};
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|State(calls): State<Arc<AtomicUsize>>| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let content = json!({
                        "thought": "keep working",
                        "status": "Step working",
                        "actions": [{"type": "wait", "ms": 50}],
                        "done": false
                    })
                    .to_string();
                    axum::Json(json!({
                        "choices": [{"message": {"content": content}}],
                        // Huge token count on gpt-4o (~$0.25+ in a single turn) to trip $0.01 cap.
                        "usage": {
                            "prompt_tokens": 50_000,
                            "completion_tokens": 20_000
                        }
                    }))
                }),
            )
            .with_state(calls.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = Options::parse_from([
            "landdive",
            "--mode",
            "sandbox",
            "--prompt",
            "Keep running",
            "--timeout",
            "15",
        ]);
        let llm = LlmConfig {
            preset: "openai".into(),
            base_url: format!("http://{addr}/v1"),
            model: "gpt-4o".into(),
            api_key: concat!("mock-", "budget-key").into(),
            max_steps: 10,
            step_delay_ms: 10,
            max_budget_usd: Some(0.01),
            ..LlmConfig::default()
        };
        opts.with_llm_config(llm, crate::llm::SttConfig::default());

        let backend = Backend::open(&opts).await?;
        run(&opts, backend, Trace::default()).await?;

        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "budget circuit breaker must stop after turn 1 exceeded max_budget_usd"
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn grounder_receives_clean_jpeg_without_grid_when_coordinate_grid_enabled() -> Result<()>
    {
        use axum::{Router, extract::State, routing::post};
        use clap::Parser;

        #[derive(Default)]
        struct RecordedImages {
            planner_b64: Option<String>,
            grounder_b64: Option<String>,
        }
        let images = Arc::new(tokio::sync::Mutex::new(RecordedImages::default()));

        fn extract_b64(body: &Value) -> Option<String> {
            body["messages"]
                .as_array()?
                .iter()
                .rev()
                .find_map(|m| m["content"].as_array())?
                .iter()
                .find_map(|p| p["image_url"]["url"].as_str())
                .and_then(|u| u.strip_prefix("data:image/jpeg;base64,"))
                .map(ToOwned::to_owned)
        }

        let app = Router::new()
            .route(
                "/planner/chat/completions",
                post(
                    |State(st): State<Arc<tokio::sync::Mutex<RecordedImages>>>,
                     body: axum::Json<Value>| async move {
                        st.lock().await.planner_b64 = extract_b64(&body.0);
                        let content = json!({
                            "thought": "locate target via grounder",
                            "status": "Locating button",
                            "actions": [{"type": "point", "target": "确认按钮"}],
                            "done": true,
                            "summary": "Located"
                        })
                        .to_string();
                        axum::Json(json!({
                            "choices": [{"message": {"content": content}}]
                        }))
                    },
                ),
            )
            .route(
                "/grounder/chat/completions",
                post(
                    |State(st): State<Arc<tokio::sync::Mutex<RecordedImages>>>,
                     body: axum::Json<Value>| async move {
                        st.lock().await.grounder_b64 = extract_b64(&body.0);
                        axum::Json(json!({
                            "choices": [{"message": {"content": r#"{"found":true,"x":310,"y":360}"#}}]
                        }))
                    },
                ),
            )
            .with_state(images.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = Options::parse_from([
            "landdive",
            "--mode",
            "sandbox",
            "--prompt",
            "点击确认按钮",
            "--timeout",
            "15",
        ]);
        let llm = LlmConfig {
            base_url: format!("http://{addr}/planner"),
            model: "mock-planner".into(),
            api_key: concat!("mock-", "planner").into(),
            coordinate_grid: true,
            max_steps: 2,
            step_delay_ms: 10,
            grounder: Some(crate::llm::GrounderConfig {
                enabled: true,
                provider: crate::llm::LlmProviderKind::OpenAiCompatible,
                preset: "custom".into(),
                base_url: format!("http://{addr}/grounder"),
                model: "mock-grounder".into(),
                api_key: String::new(),
                api_key_env: String::new(),
            }),
            ..LlmConfig::default()
        };
        opts.with_llm_config(llm, crate::llm::SttConfig::default());

        let backend = Backend::open(&opts).await?;
        run(&opts, backend, Trace::default()).await?;

        let rec = images.lock().await;
        let planner_img = rec.planner_b64.as_deref().expect("planner received image");
        let grounder_img = rec
            .grounder_b64
            .as_deref()
            .expect("grounder received image");
        assert_ne!(
            planner_img, grounder_img,
            "grounder must receive a clean JPEG without the coordinate grid drawn for planner"
        );
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn controlled_session_emits_reply_even_when_screen_ink_is_enabled() -> Result<()> {
        use axum::{Router, routing::post};
        use clap::Parser;

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                let content = json!({
                    "thought": "answer user",
                    "status": "Done",
                    "reply": "已完成并在聊天栏展示回复",
                    "actions": [],
                    "done": true,
                    "summary": "已完成并在聊天栏展示回复"
                })
                .to_string();
                axum::Json(json!({
                    "choices": [{"message": {"content": content}}]
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut opts = Options::parse_from([
            "landdive",
            "--mode",
            "sandbox",
            "--prompt",
            "汇报当前页面状态",
            "--timeout",
            "15",
        ]);
        let llm = LlmConfig {
            base_url: format!("http://{addr}/v1"),
            model: "mock-vl".into(),
            api_key: concat!("mock-", "ink-reply").into(),
            max_steps: 3,
            step_delay_ms: 10,
            ..LlmConfig::default()
        };
        opts.with_llm_config(llm, crate::llm::SttConfig::default());

        let mut backend = Backend::open(&opts).await?;
        backend.screen.ink = true;

        let (_ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let cancel_handle = cancel.clone();

        let session_task = tokio::spawn(async move {
            run_controlled(
                &opts,
                backend,
                Trace::default(),
                ctrl_rx,
                obs_tx,
                cancel_handle,
            )
            .await
        });

        let mut saw_reply = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(2), obs_rx.recv()).await {
                Ok(Some(SessionEvent::Reply(text))) => {
                    saw_reply = Some(text);
                    cancel.cancel();
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        }
        cancel.cancel();
        let _ = session_task.await?;
        server.abort();

        assert_eq!(saw_reply.as_deref(), Some("已完成并在聊天栏展示回复"));
        Ok(())
    }

    #[test]
    fn sensitive_foreground_respects_builtin_flag_and_enterprise_extra_processes() {
        let normal = win_uia::ForegroundUiSnapshot {
            window_title: "Notepad".into(),
            process_name: "notepad.exe".into(),
            elements: Vec::new(),
            sensitive_rects: Vec::new(),
            is_sensitive_app: false,
        };
        assert!(!is_sensitive_foreground(&normal));

        let builtin_sensitive = win_uia::ForegroundUiSnapshot {
            is_sensitive_app: true,
            ..normal.clone()
        };
        assert!(is_sensitive_foreground(&builtin_sensitive));

        let policy = crate::policy::EnterprisePolicy {
            extra_sensitive_processes: vec!["corp-vault.exe".into()],
            ..Default::default()
        };
        assert!(policy.is_extra_sensitive_process("CORP-VAULT.EXE"));
        assert!(!policy.is_extra_sensitive_process("notepad.exe"));
    }

    #[test]
    fn goal_memory_assembly_collects_lessons_and_skips_disabled_or_privacy_paused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(crate::task_memory::MEMORY_FILE_NAME);
        let cfg = LlmConfig {
            model: "gpt-4o".into(),
            agent_mode: AgentMode::Drive,
            ..LlmConfig::default()
        };

        let stats = Arc::new(Mutex::new(GoalStats {
            steps: 4,
            summary: "已将微信群报销单整理到 Excel".into(),
            ..GoalStats::default()
        }));
        record_observed_app(&stats, "WeChat.exe");
        record_observed_app(&stats, "wechat.exe");
        record_observed_app(&stats, "1Password.exe");
        record_observed_app(&stats, "EXCEL.EXE");
        record_goal_lesson(&stats, "先按 Ctrl+S 避免弹窗阻塞");
        record_goal_lesson(&stats, "先按 ctrl+s 避免弹窗阻塞");
        record_goal_lesson(&stats, "优先使用 UIA 控件直点");
        record_goal_lesson(&stats, "教训3");
        record_goal_lesson(&stats, "教训4");
        record_goal_lesson(&stats, "教训5超出上限应丢弃");

        let snap = stats.lock().unwrap().clone();
        assert_eq!(snap.observed_apps, vec!["WeChat.exe", "EXCEL.EXE"]);
        assert_eq!(snap.lessons.len(), MAX_GOAL_MEMORY_LESSONS);

        assert!(!record_goal_memory_to_path(
            &path,
            false,
            "整理微信报销表格",
            &cfg,
            TaskOutcome::Completed,
            &snap,
            None,
            "任务已完成",
        )?);
        assert!(!path.exists());

        let paused = GoalStats {
            privacy_paused: true,
            ..snap.clone()
        };
        assert!(!record_goal_memory_to_path(
            &path,
            true,
            "整理微信报销表格",
            &cfg,
            TaskOutcome::Stopped,
            &paused,
            Some(SENSITIVE_APP_PAUSE_NOTICE),
            SENSITIVE_APP_PAUSE_NOTICE,
        )?);
        assert!(!path.exists());

        assert!(record_goal_memory_to_path(
            &path,
            true,
            "整理微信报销表格到 Excel",
            &cfg,
            TaskOutcome::Completed,
            &snap,
            None,
            "任务已完成",
        )?);
        let recalled = crate::task_memory::recall_for_goal_from_path(
            &path,
            "微信报销 Excel",
            crate::task_memory::DEFAULT_MAX_INJECT_ENTRIES,
            crate::task_memory::DEFAULT_MAX_INJECT_CHARS,
        )
        .expect("recalled memory block expected");
        let effective = compose_effective_context("用户偏好中文", "补充说明", Some(&recalled));
        assert!(effective.contains("用户偏好中文\n\n补充说明\n\n"));
        assert!(effective.contains("CROSS-SESSION TASK MEMORY"));
        assert!(effective.contains("先按 Ctrl+S 避免弹窗阻塞"));
        Ok(())
    }

    #[tokio::test]
    async fn acquire_fresh_frame_rejects_stale_buffer_waits_for_fresh_push_and_notifies_stall()
    -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Case 1: Stale frame in buffer must be rejected until a fresh frame is pushed.
        let buf = Arc::new(LiveFrameBuffer::new());
        let old_seq = buf.push(VideoFrame::jpeg(vec![0xFF, 0xD8, 0x01, 0xD9]));
        tokio::time::sleep(Duration::from_millis(20)).await;

        let pusher = buf.clone();
        let push_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            pusher.push(VideoFrame::jpeg(vec![0xFF, 0xD8, 0x02, 0xD9]))
        });

        let stall_hits = Arc::new(AtomicUsize::new(0));
        let stall_hits_clone = stall_hits.clone();
        let (seq_opt, _frame) = acquire_fresh_frame_with(
            &buf,
            Duration::from_millis(10),
            Duration::from_millis(120),
            Duration::from_millis(300),
            || async { anyhow::bail!("fallback should not run when stream recovers promptly") },
            move |_| {
                let hits = stall_hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await?;
        let new_seq = push_task.await?;
        assert_eq!(seq_opt, Some(new_seq));
        assert_ne!(seq_opt, Some(old_seq));
        assert_eq!(stall_hits.load(Ordering::SeqCst), 0);

        // Case 2: Persistent stale buffer notifies stall and recovers via fallback capture retries.
        let stale_buf = LiveFrameBuffer::new();
        stale_buf.push(VideoFrame::jpeg(vec![0xFF, 0xD8, 0x03, 0xD9]));
        tokio::time::sleep(Duration::from_millis(20)).await;

        let fallback_attempts = Arc::new(AtomicUsize::new(0));
        let fallback_attempts_clone = fallback_attempts.clone();
        let stall_notified = Arc::new(AtomicUsize::new(0));
        let stall_notified_clone = stall_notified.clone();

        let (seq_opt, _frame) = acquire_fresh_frame_with(
            &stale_buf,
            Duration::from_millis(5),
            Duration::from_millis(15),
            Duration::from_millis(600),
            move || {
                let attempts = fallback_attempts_clone.clone();
                async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    if n < 2 {
                        anyhow::bail!("transient capture error #{n}");
                    }
                    Ok(VideoFrame::jpeg(vec![0xFF, 0xD8, 0x04, 0xD9]))
                }
            },
            move |age| {
                let notified = stall_notified_clone.clone();
                async move {
                    assert!(age.is_some());
                    notified.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await?;
        assert_eq!(seq_opt, None);
        assert_eq!(fallback_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(stall_notified.load(Ordering::SeqCst), 1);

        // Case 3: Never returns stale frame when both stream and fallback remain failed past budget.
        let err = acquire_fresh_frame_with(
            &stale_buf,
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(50),
            || async { anyhow::bail!("capture still stalled") },
            |_| async {},
        )
        .await
        .expect_err("stale buffer must fail after stall budget rather than returning stale frame");
        assert!(err.to_string().contains("Timed out waiting"));
        Ok(())
    }
}
