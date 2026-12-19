//! Native multi-LLM visual agent session runtime built on top of `crate::session::Session`.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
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
    backend::{Backend, Capture, win_hooks::GlobalEscStop, win_uia},
    frame::{FrameEncoding, VideoFrame},
    ink::Tone,
    llm::{
        client::{LlmClient, LlmMessage},
        config::{AgentMode, LlmConfig, redact_secret},
        instant,
        live::{LiveHost, run_live_goal},
        prompt::{
            AgentAction, AgentTurn, build_system_prompt, make_ink_text, parse_agent_turn,
            resolve_uia_element_action, translate_action,
        },
        safety::{build_dry_run_preview, check_dangerous_with_options, is_acting_command},
        stream::{FrameDiffDetector, LiveFrameBuffer, prepare_video_frame_for_llm},
    },
    options::{Mode, Options},
    protocol::{Screen, Trace},
    session::{self, ConnectionState, ControlCommand, Incoming, Packet, SessionEvent},
};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const COMMAND_ACK_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_HISTORY_MESSAGES: usize = 12;
const MAX_ASSISTANT_HISTORY_CHARS: usize = 2000;
const UIA_MAX_ELEMENTS: usize = 80;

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
    let capture_origin = backend.capture_origin();
    let stay_connected = opts.interactive || opts.bar || opts.ui;

    let driver = AgentDriver::new(
        opts,
        llm_cfg,
        llm_client,
        capture,
        screen,
        capture_origin,
        stay_connected,
        None,
    );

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
    let capture_origin = backend.capture_origin();

    let driver = AgentDriver::new(
        opts,
        llm_cfg,
        llm_client,
        capture,
        screen,
        capture_origin,
        true,
        Some(observer.clone()),
    );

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

struct AgentDriver {
    mode: Mode,
    llm_cfg: LlmConfig,
    llm_client: LlmClient,
    grounder_client: Option<LlmClient>,
    capture: Capture,
    screen: Screen,
    capture_origin: (i32, i32),
    stay_connected: bool,
    initial_prompt: Option<String>,
    base_context: String,
    actions_summary: Option<String>,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
}

impl AgentDriver {
    #[allow(clippy::too_many_arguments)]
    fn new(
        opts: &Options,
        llm_cfg: LlmConfig,
        llm_client: LlmClient,
        capture: Capture,
        screen: Screen,
        capture_origin: (i32, i32),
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
        Self {
            mode: opts.mode,
            llm_cfg,
            llm_client,
            grounder_client,
            capture,
            screen,
            capture_origin,
            stay_connected,
            initial_prompt,
            base_context,
            actions_summary,
            observer,
        }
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

    async fn run(self, peer: session::Peer) -> Result<()> {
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

            // Drain stale acks from any prior interrupted goal.
            while ack_rx.try_recv().is_ok() {}

            let goal_outcome = {
                let run_fut = self.execute_goal(
                    goal_counter,
                    &goal,
                    &incoming,
                    &mut ack_rx,
                    &dynamic_context,
                    &frame_buffer,
                );
                let esc_fut = async {
                    if let Some((_, rx)) = &mut esc_guard {
                        let _ = rx.wait_for(|&stopped| stopped).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                tokio::select! {
                    biased;
                    _ = esc_fut => GoalOutcome::EmergencyStop,
                    new_goal = goal_rx.recv(), if self.stay_connected => {
                        match new_goal {
                            Some(next) => GoalOutcome::Preempted(next),
                            None => GoalOutcome::ChannelClosed,
                        }
                    }
                    res = run_fut => GoalOutcome::Finished(res),
                }
            };

            match goal_outcome {
                GoalOutcome::EmergencyStop => {
                    Self::send_release(&incoming, goal_counter).await;
                    let msg = "已通过双按 Esc 紧急停止 (Emergency stopped)";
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
                GoalOutcome::Preempted(next_goal) => {
                    Self::send_release(&incoming, goal_counter).await;
                    self.emit_log("Switching to newer user instruction".into());
                    pending_goal = Some(next_goal);
                }
                GoalOutcome::ChannelClosed => break,
                GoalOutcome::Finished(Ok(())) => {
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
                    eprintln!("[LLM ERROR] {clean}");
                    self.emit_log(format!("执行失败: {clean}"));
                    Self::send_status(&incoming, &format!("执行失败: {clean}")).await;
                    if let Some(obs) = &self.observer {
                        let _ = obs.send(SessionEvent::Status {
                            text: format!("执行失败: {clean}"),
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
    ) -> Result<(Vec<String>, bool)> {
        if commands.is_empty() {
            return Ok((vec!["- no commands executed".to_owned()], false));
        }

        let mut updates = Vec::with_capacity(commands.len());
        let mut id_to_kind: HashMap<String, String> = HashMap::with_capacity(commands.len());
        let mut expected_ids = Vec::with_capacity(commands.len());

        for (idx, cmd) in commands.into_iter().enumerate() {
            let cmd_id = format!("llm_{goal_id}_{step}_{idx}");
            let kind = cmd["type"]
                .as_str()
                .unwrap_or("unknown")
                .to_owned();
            id_to_kind.insert(cmd_id.clone(), kind);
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

        let outcomes = wait_for_command_results(ack_rx, &expected_ids).await?;
        let mut notes = Vec::with_capacity(expected_ids.len());
        let mut confirm_rejected = false;
        for id in &expected_ids {
            let kind = id_to_kind
                .get(id)
                .map(String::as_str)
                .unwrap_or("command");
            let ok = outcomes.get(id).copied().unwrap_or(false);
            if !ok && kind == "computer.confirm" {
                confirm_rejected = true;
            }
            notes.push(format!(
                "- {kind}: {}",
                if ok { "succeeded" } else { "failed" }
            ));
        }
        Ok((notes, confirm_rejected))
    }

    async fn execute_goal(
        &self,
        goal_id: u64,
        goal: &str,
        incoming: &Incoming,
        ack_rx: &mut mpsc::UnboundedReceiver<Value>,
        dynamic_context: &Arc<Mutex<String>>,
        frame_buffer: &Arc<LiveFrameBuffer>,
    ) -> Result<()> {
        // Level 1: Zero-model instant local command routing (~1ms, 0 tokens).
        if self.llm_cfg.instant_commands
            && !self.llm_cfg.realtime_game_mode
            && let Some(matched) = instant::try_match(goal)
        {
            self.emit_log(format!(
                "Instant command (0 tokens): {}",
                matched.description
            ));
            Self::send_status(incoming, &format!("瞬间执行 · {}", matched.description)).await;

            let batch = apply_command_policy(
                matched.commands,
                goal,
                self.screen,
                &self.llm_cfg,
                1,
            );
            for note in &batch.notes {
                self.emit_log(note.clone());
            }

            let (_, confirm_rejected) = self
                .dispatch_commands(goal_id, 0, batch.commands, incoming, ack_rx)
                .await?;
            if confirm_rejected {
                let notice = "高危操作未获确认，当前任务已停止。";
                self.emit_log(notice.to_owned());
                Self::send_status(incoming, notice).await;
                return Ok(());
            }

            let summary = match self.llm_cfg.agent_mode {
                AgentMode::DryRun => format!("演练预览（0 tokens）：{}", matched.description),
                AgentMode::Guide if batch.notes.iter().any(|n| n.contains("Guide mode blocked")) => {
                    format!("Guide 模式已拦截执行：{}", matched.description)
                }
                _ => format!("已完成（0 tokens）：{}", matched.description),
            };
            self.emit_log(summary.clone());
            Self::send_status(incoming, &summary).await;
            return Ok(());
        }

        // Route Gemini Live real-time screen-share WebSocket provider to the bidirectional live engine.
        if self.llm_cfg.is_live_stream() {
            let effective_context = {
                let extra = dynamic_context
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if extra.is_empty() {
                    self.base_context.clone()
                } else if self.base_context.is_empty() {
                    extra
                } else {
                    format!("{}\n\n{extra}", self.base_context)
                }
            };
            struct DriverLiveHost<'a> {
                driver: &'a AgentDriver,
                goal_id: u64,
                incoming: &'a Incoming,
                ack_rx: &'a mut mpsc::UnboundedReceiver<Value>,
            }
            impl LiveHost for DriverLiveHost<'_> {
                fn log(&mut self, msg: String) {
                    self.driver.emit_log(msg);
                }
                fn status<'a>(
                    &'a mut self,
                    msg: String,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
                    Box::pin(async move {
                        AgentDriver::send_status(self.incoming, &msg).await;
                    })
                }
                fn exec_batch<'a>(
                    &'a mut self,
                    step: u32,
                    commands: Vec<Value>,
                    hint: String,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<(Vec<String>, bool)>> + Send + 'a>,
                > {
                    Box::pin(async move {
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
                        self.driver
                            .dispatch_commands(
                                self.goal_id,
                                step,
                                prepared.commands,
                                self.incoming,
                                self.ack_rx,
                            )
                            .await
                    })
                }
            }
            let mut host = DriverLiveHost {
                driver: self,
                goal_id,
                incoming,
                ack_rx,
            };
            return run_live_goal(
                goal,
                self.screen,
                &self.llm_cfg,
                &effective_context,
                frame_buffer,
                Some(&self.capture),
                &mut host,
            )
            .await;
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
        let mut step: u32 = 0;

        loop {
            step = step.saturating_add(1);
            if max_steps > 0 && step > max_steps {
                let msg = format!("已达最大步数限制 ({max_steps} 步)");
                self.emit_log(msg.clone());
                Self::send_status(incoming, &msg).await;
                return Ok(());
            }

            let step_tag = if max_steps == 0 {
                format!("[第 {step} 步]")
            } else {
                format!("[{step}/{max_steps}]")
            };

            Self::send_status(
                incoming,
                &format!(
                    "{step_tag} {mode_label} · {}…",
                    if use_uia { "实时画面与 UIA 感知中" } else { "获取实时屏幕流" }
                ),
            )
            .await;

            // 1. Grab latest live screen frame from the shared `LiveFrameBuffer` (zero-decode when raw)
            //    with optional zero-model change gating during passive wait phases.
            let stream_frame = {
                let gate_threshold = if self.llm_cfg.realtime_game_mode && prev_turn_was_passive {
                    self.llm_cfg.frame_diff_threshold
                } else {
                    0.0
                };
                let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
                loop {
                    let live_raw = if let Some((seq, frame)) = frame_buffer.latest() {
                        last_frame_seq = seq;
                        frame
                    } else {
                        let raw_jpeg = self
                            .capture
                            .jpeg()
                            .await
                            .context("Failed to capture screen JPEG")?;
                        VideoFrame::jpeg(raw_jpeg)
                    };
                    let prepared = prepare_video_frame_for_llm(
                        &live_raw,
                        self.screen.width,
                        self.screen.height,
                        self.llm_cfg.max_image_width,
                        draw_grid,
                    )?;
                    if gate_threshold <= 0.0
                        || tokio::time::Instant::now() >= wait_deadline
                        || diff_detector.peek_diff(&prepared.signature) >= gate_threshold
                    {
                        diff_detector.commit(prepared.signature.clone());
                        break prepared;
                    }
                    let _ = frame_buffer
                        .wait_next(last_frame_seq, Duration::from_millis(180))
                        .await;
                }
            };
            let prepared = stream_frame.prepared;
            let b64 = BASE64.encode(&prepared.jpeg);

            // 2. Capture raw physical-coordinate Windows UIA snapshot (automatically skipped in game mode).
            let raw_uia_opt = if use_uia {
                win_uia::snapshot_foreground(
                    self.screen.width,
                    self.screen.height,
                    self.capture_origin.0,
                    self.capture_origin.1,
                    UIA_MAX_ELEMENTS,
                )
                .await
            } else {
                None
            };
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
                     {step_desc} Current screenshot resolution: {}x{}.\n\
                     Previous step feedback:\n{last_feedback}\n\
                     Verify the updated screen and emit the next JSON turn (or set done=true if complete).",
                    prepared.sent_width, prepared.sent_height
                )
            };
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
                if extra.is_empty() {
                    self.base_context.clone()
                } else if self.base_context.is_empty() {
                    extra
                } else {
                    format!("{}\n\n{extra}", self.base_context)
                }
            };

            let system_prompt = build_system_prompt(
                self.screen,
                &self.llm_cfg,
                &effective_context,
                self.actions_summary.as_deref(),
                self.mode == Mode::Windows,
            );

            // 4. Query primary vision LLM provider (Planner).
            Self::send_status(
                incoming,
                &format!("{step_tag} {mode_label} · 模型推理中 ({model_name})…"),
            )
            .await;
            let raw_reply = self
                .llm_client
                .chat_vision(&system_prompt, &history)
                .await?;

            let assistant_record: String = raw_reply
                .chars()
                .take(MAX_ASSISTANT_HISTORY_CHARS)
                .collect();
            history.push(LlmMessage {
                role: "assistant".to_owned(),
                text: assistant_record,
                image_jpeg_b64: None,
            });

            // 5. Parse structured turn.
            let turn = parse_agent_turn(&raw_reply)?;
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
                            match grounder
                                .locate_target(
                                    &b64,
                                    prepared.sent_width,
                                    prepared.sent_height,
                                    target,
                                )
                                .await
                            {
                                Ok(Some((gx, gy))) => {
                                    let px = (gx * prepared.scale_x)
                                        .round()
                                        .clamp(0.0, f64::from(self.screen.width.saturating_sub(1)))
                                        as i64;
                                    let py = (gy * prepared.scale_y)
                                        .round()
                                        .clamp(0.0, f64::from(self.screen.height.saturating_sub(1)))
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
                                Ok(None) => {
                                    resolution_notes.push(format!(
                                        "- 定位器未在当前截图中找到「{target}」，请改用像素坐标或调整描述重试"
                                    ));
                                }
                                Err(err) => {
                                    let g_secret = self
                                        .llm_cfg
                                        .grounder
                                        .as_ref()
                                        .and_then(|g| g.resolve_api_key());
                                    let clean =
                                        redact_secret(&format!("{err:#}"), g_secret.as_deref());
                                    resolution_notes.push(format!(
                                        "- 定位器调用失败（{target}）：{clean}，请改用像素坐标重试"
                                    ));
                                }
                            }
                        } else {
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
            let prepared_batch =
                apply_command_policy(raw_commands, &hint, self.screen, &self.llm_cfg, step as usize);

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
                } else if !self.screen.ink
                    && let Some(obs) = &self.observer
                {
                    let _ = obs.send(SessionEvent::Reply(reply_text.to_owned()));
                }
            }

            prev_turn_was_passive = !commands.iter().any(is_acting_command);

            // 7. Dispatch batch to Session and wait for `computer.command.results`.
            if !commands.is_empty() {
                Self::send_status(
                    incoming,
                    &format!("{step_tag} 正在执行 {} 个动作…", commands.len()),
                )
                .await;
            }
            let (exec_notes, confirm_rejected) = self
                .dispatch_commands(goal_id, step, commands, incoming, ack_rx)
                .await?;
            step_notes.extend(exec_notes);
            last_feedback = step_notes.join("\n");

            if confirm_rejected {
                let notice = "高危操作未获确认，当前任务已停止。";
                self.emit_log(notice.to_owned());
                Self::send_status(incoming, notice).await;
                return Ok(());
            }

            if turn.done {
                let done_summary = final_text.unwrap_or("Task completed");
                self.emit_log(format!("Done in {step} step(s): {done_summary}"));
                Self::send_status(incoming, done_summary).await;
                return Ok(());
            }

            let delay_ms = self.llm_cfg.effective_step_delay_ms();
            if (max_steps == 0 || step < max_steps) && delay_ms > 0 {
                sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
}

enum GoalOutcome {
    Finished(Result<()>),
    EmergencyStop,
    Preempted(String),
    ChannelClosed,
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
) -> Result<HashMap<String, bool>> {
    ensure!(!expected_ids.is_empty(), "No expected command IDs");
    let mut outcomes = HashMap::with_capacity(expected_ids.len());
    let deadline = tokio::time::Instant::now() + COMMAND_ACK_TIMEOUT;

    while outcomes.len() < expected_ids.len() {
        let event = tokio::time::timeout_at(deadline, ack_rx.recv())
            .await
            .context("Timed out waiting for command execution results")?
            .context("Session closed while waiting for command results")?;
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
                        batch
                            .commands
                            .extend(build_dry_run_preview(&cmd, tag_step));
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
                if acting
                    && llm_cfg.confirm_dangerous
                    && let Some((title, detail)) = check_dangerous_with_options(
                        &cmd,
                        hint,
                        !llm_cfg.realtime_game_mode,
                    )
                {
                    batch
                        .notes
                        .push(format!("Dangerous action requires confirmation: {title}"));
                    batch.commands.push(json!({
                        "type": "computer.confirm",
                        "title": title,
                        "detail": detail,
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
        })
        .collect();
    win_uia::ForegroundUiSnapshot {
        window_title: snap.window_title.clone(),
        process_name: snap.process_name.clone(),
        elements,
    }
}

fn trim_history(history: &mut Vec<LlmMessage>, max_messages: usize) {
    if history.len() <= max_messages {
        return;
    }
    let drain_count = history.len() - max_messages;
    history.drain(..drain_count);
}

#[cfg(test)]
mod tests {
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
        };
        let scaled = scale_uia_snapshot(&snap, 2.0, 2.0);
        assert_eq!(scaled.elements[0].x, 100);
        assert_eq!(scaled.elements[0].y, 50);
        assert_eq!(scaled.elements[0].w, 40);
        assert_eq!(scaled.elements[0].h, 20);
        assert_eq!(scaled.elements[0].center_x, 120);
        assert_eq!(scaled.elements[0].center_y, 60);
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
}
