//! Local always-listening wake-word and stop-word controller for hands-free control.
//!
//! Full offline ONNX keyword spotting (`tract-onnx`, `rustfft`, `bzip2-rs`, `tar`) is gated
//! behind the optional Cargo feature `wake-word` so the default Windows desktop build stays
//! minimal and fast to compile.

/// Human-readable status notice emitted when wake-word mode is requested on a standard slim
/// build compiled without `--features wake-word`.
pub const WAKE_WORD_DISABLED_NOTICE: &str =
    "标准轻量版未编译本地唤醒词，可用 --features wake-word 启用";

#[cfg(feature = "wake-word")]
mod audio;
#[cfg(feature = "wake-word")]
mod bpe;
#[cfg(feature = "wake-word")]
mod fbank;
#[cfg(feature = "wake-word")]
mod kws;
#[cfg(feature = "wake-word")]
pub mod model;

#[cfg(feature = "wake-word")]
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(feature = "wake-word")]
use anyhow::{Context, Result};
#[cfg(feature = "wake-word")]
use tokio::sync::mpsc;
#[cfg(feature = "wake-word")]
use tokio_util::sync::CancellationToken;

#[cfg(feature = "wake-word")]
use crate::{
    backend::Backend,
    options::{Options, WakeConfig},
    protocol::Trace,
    session::{ConnectionState, ControlCommand, SessionEvent},
};

#[cfg(feature = "wake-word")]
pub use audio::{Chime, play_chime};
#[cfg(feature = "wake-word")]
pub use kws::{Detection, KeywordSpotter, WakeKind, WakePhase};

#[cfg(feature = "wake-word")]
const TRIGGER_COOLDOWN: Duration = Duration::from_millis(1_500);

#[cfg(feature = "wake-word")]
#[derive(Clone, Debug)]
pub enum WakeEvent {
    Status(String),
    Listening,
    MicLevel(f32),
    Triggered(Detection),
    Error(String),
}

#[cfg(feature = "wake-word")]
pub struct WakeHandle {
    phase: Arc<AtomicU8>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "wake-word")]
fn encode_phase(phase: WakePhase) -> u8 {
    match phase {
        WakePhase::Standby => 0,
        WakePhase::Active => 1,
    }
}

#[cfg(feature = "wake-word")]
fn decode_phase(value: u8) -> WakePhase {
    if value == 0 {
        WakePhase::Standby
    } else {
        WakePhase::Active
    }
}

#[cfg(feature = "wake-word")]
impl WakeHandle {
    pub fn start(
        config: WakeConfig,
        mic_device: Option<String>,
        initial_phase: WakePhase,
        events: mpsc::UnboundedSender<WakeEvent>,
    ) -> Self {
        let phase = Arc::new(AtomicU8::new(encode_phase(initial_phase)));
        let cancel = CancellationToken::new();
        let phase_bg = phase.clone();
        let cancel_bg = cancel.clone();

        let task = tokio::spawn(async move {
            if let Err(e) =
                run_listener(config, mic_device, phase_bg, cancel_bg, events.clone()).await
            {
                let _ = events.send(WakeEvent::Error(format!("{e:#}")));
            }
        });

        Self {
            phase,
            cancel,
            task,
        }
    }

    pub fn set_phase(&self, phase: WakePhase) {
        self.phase.store(encode_phase(phase), Ordering::Relaxed);
    }

    pub async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
    }
}

#[cfg(feature = "wake-word")]
async fn run_listener(
    config: WakeConfig,
    mic_device: Option<String>,
    phase: Arc<AtomicU8>,
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<WakeEvent>,
) -> Result<()> {
    config.validate()?;

    #[cfg(not(windows))]
    if crate::options::executable("pacat").is_none() {
        anyhow::bail!("Install pacat for wake-word microphone access");
    }

    let model_dir = config.model_dir.clone();
    let status_tx = events.clone();
    let files = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        res = model::ensure_model(model_dir.as_deref(), |msg| {
            let _ = status_tx.send(WakeEvent::Status(msg.to_owned()));
        }) => res?,
    };

    if cancel.is_cancelled() {
        return Ok(());
    }

    let _ = events.send(WakeEvent::Status(
        "Loading offline wake-word engine…".into(),
    ));
    let start_phrases = config.start_phrases.clone();
    let stop_phrases = config.stop_phrases.clone();
    let threshold = config.threshold;
    let spotter = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        res = tokio::task::spawn_blocking(move || {
            KeywordSpotter::load(&files, &start_phrases, &stop_phrases, threshold)
        }) => res.context("Wake-word loader panicked")??,
    };

    if cancel.is_cancelled() {
        return Ok(());
    }

    let mut mic = audio::MicStream::open(mic_device.as_deref(), cancel.clone())?;
    enum InferenceInput {
        Samples(Vec<f32>),
        Reset,
    }
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<InferenceInput>(16);

    let events_det = events.clone();
    let phase_det = phase.clone();
    let cancel_det = cancel.clone();
    let inference_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut spotter = spotter;
        let mut last_trigger: Option<Instant> = None;
        while let Some(input) = pcm_rx.blocking_recv() {
            if cancel_det.is_cancelled() {
                break;
            }
            match input {
                InferenceInput::Reset => {
                    spotter.reset_all()?;
                }
                InferenceInput::Samples(chunk) => {
                    spotter.set_phase(decode_phase(phase_det.load(Ordering::Relaxed)));
                    if let Some(det) = spotter.accept_samples(&chunk)? {
                        let now = Instant::now();
                        let cooled_down = last_trigger.is_none_or(|prev| {
                            now.saturating_duration_since(prev) >= TRIGGER_COOLDOWN
                        });
                        if cooled_down {
                            last_trigger = Some(now);
                            let _ = events_det.send(WakeEvent::Triggered(det));
                        }
                    }
                }
            }
        }
        Ok(())
    });

    let mut level_meter = audio::WakeLevelMeter::default();
    let mut mic_error: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            ev = mic.next_event() => {
                let Some(ev) = ev else {
                    if !cancel.is_cancelled() {
                        mic_error = Some("Wake-word microphone stream closed unexpectedly".into());
                    }
                    break;
                };
                match ev {
                    audio::MicEvent::Samples(chunk) => {
                        let standby =
                            decode_phase(phase.load(Ordering::Relaxed)) == WakePhase::Standby;
                        if let Some(level) = level_meter.push(&chunk, !standby) {
                            let _ = events.send(WakeEvent::MicLevel(level));
                        }
                        if pcm_tx.try_send(InferenceInput::Samples(chunk)).is_err() {
                            // Drop oldest/overflow chunks under heavy CPU load rather than stalling audio.
                        }
                    }
                    audio::MicEvent::Reconnecting(msg) => {
                        let _ = events.send(WakeEvent::Status(msg));
                    }
                    audio::MicEvent::Ready { recovered } => {
                        if recovered {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                _ = pcm_tx.send(InferenceInput::Reset) => {}
                            }
                        }
                        let _ = events.send(WakeEvent::Listening);
                    }
                    audio::MicEvent::Failed(err) => {
                        mic_error = Some(err);
                        break;
                    }
                }
            }
        }
    }

    drop(pcm_tx);
    drop(mic);
    let inference_res = match inference_task.await {
        Ok(res) => res,
        Err(e) => Err(anyhow::anyhow!("Wake-word inference panicked: {e}")),
    };
    if let Some(err) = mic_error {
        anyhow::bail!("{err}");
    }
    inference_res
}

/// Run headless always-listening mode (`landdive --mode windows --wake-word`):
/// stays in local-only standby until a start phrase is spoken, runs a live
/// `--mic` session until a stop phrase, model `computer.hangup`, timeout, or
/// `Ctrl+C`, then returns to standby cleanly.
#[cfg(feature = "wake-word")]
pub async fn run_headless(opts: Options) -> Result<()> {
    let wake_cfg = opts.wake_config();
    wake_cfg.validate()?;
    let trace = Trace::open(opts.trace.as_deref())?;

    let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
    let wake = WakeHandle::start(
        wake_cfg.clone(),
        opts.mic_device(),
        WakePhase::Standby,
        wake_tx,
    );

    struct Active {
        control: mpsc::Sender<ControlCommand>,
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    let (session_ev_tx, mut session_ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let mut active: Option<Active> = None;

    println!(
        "[WAKE] Starting hands-free listener (start: \"{}\", stop: \"{}\") — press Ctrl+C to exit",
        wake_cfg.primary_start_phrase(),
        wake_cfg.primary_stop_phrase()
    );

    let result: Result<()> = loop {
        if active.as_ref().is_some_and(|s| s.task.is_finished()) {
            active = None;
            wake.set_phase(WakePhase::Standby);
        }

        tokio::select! {
            signal = crate::interrupt() => {
                println!("[WAKE] Shutting down");
                break signal;
            }
            ev = session_ev_rx.recv() => {
                if let Some(ev) = ev {
                    match ev {
                        SessionEvent::State(ConnectionState::Connected) => {
                            if wake_cfg.chimes {
                                play_chime(Chime::Ready, opts.speaker_device());
                            }
                            println!("[WAKE] Live — say \"{}\" to stop", wake_cfg.primary_stop_phrase());
                        }
                        SessionEvent::State(ConnectionState::Disconnected) => {
                            if let Some(session) = active.take() {
                                let _ =
                                    tokio::time::timeout(Duration::from_secs(2), session.task).await;
                            }
                            wake.set_phase(WakePhase::Standby);
                            println!("[WAKE] Standby — listening locally for \"{}\"", wake_cfg.primary_start_phrase());
                        }
                        _ => {}
                    }
                }
            }
            ev = wake_rx.recv() => {
                let Some(ev) = ev else {
                    break Ok(());
                };
                match ev {
                    WakeEvent::Status(msg) => println!("[WAKE] {msg}"),
                    WakeEvent::Listening => {
                        if active.is_some() {
                            println!(
                                "[WAKE] Live — microphone ready, say \"{}\" to stop",
                                wake_cfg.primary_stop_phrase()
                            );
                        } else {
                            println!(
                                "[WAKE] Standby — listening locally for \"{}\"",
                                wake_cfg.primary_start_phrase()
                            );
                        }
                    }
                    WakeEvent::MicLevel(_) => {}
                    WakeEvent::Error(err) => {
                        break Err(anyhow::anyhow!("Wake-word listener failed: {err}"));
                    }
                    WakeEvent::Triggered(det) => match det.kind {
                        WakeKind::Start if active.is_none() => {
                            println!("[WAKE] Heard \"{}\" ({:.2}) — connecting…", det.phrase, det.score);
                            if wake_cfg.chimes {
                                play_chime(Chime::Wake, opts.speaker_device());
                            }
                            wake.set_phase(WakePhase::Active);

                            let mut session_opts = opts.clone();
                            session_opts.set_mic(true);
                            let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
                            let cancel = CancellationToken::new();
                            let cancel_child = cancel.clone();
                            let trace_child = trace.clone();
                            let ev_tx = session_ev_tx.clone();
                            let task = tokio::spawn(async move {
                                let backend = match Backend::open(&session_opts).await {
                                    Ok(b) => b,
                                    Err(e) => {
                                        eprintln!("[WAKE] Backend error: {e:#}");
                                        let _ = ev_tx.send(SessionEvent::State(ConnectionState::Disconnected));
                                        return;
                                    }
                                };
                                if let Err(e) = crate::native::run_controlled(
                                    &session_opts,
                                    backend,
                                    trace_child,
                                    ctrl_rx,
                                    ev_tx,
                                    cancel_child,
                                ).await {
                                    eprintln!("[WAKE] Session error: {e:#}");
                                }
                            });
                            active = Some(Active {
                                control: ctrl_tx,
                                cancel,
                                task,
                            });
                        }
                        WakeKind::Stop if active.is_some() => {
                            println!("[WAKE] Heard \"{}\" ({:.2}) — stopping session", det.phrase, det.score);
                            if wake_cfg.chimes {
                                play_chime(Chime::Stop, opts.speaker_device());
                            }
                            if let Some(session) = active.take() {
                                session.cancel.cancel();
                                let _ = session.control.try_send(ControlCommand::Disconnect);
                                let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
                            }
                            wake.set_phase(WakePhase::Standby);
                        }
                        _ => {}
                    }
                }
            }
        }
    };

    if let Some(session) = active.take() {
        session.cancel.cancel();
        let _ = session.control.try_send(ControlCommand::Disconnect);
        let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
    }
    wake.stop().await;
    result
}

// ---------------------------------------------------------------------------
// Slim build compatibility stubs (`#[cfg(not(feature = "wake-word"))]`)
// ---------------------------------------------------------------------------

#[cfg(not(feature = "wake-word"))]
mod stub {
    use std::sync::atomic::{AtomicU8, Ordering};

    use anyhow::{Result, bail};
    use tokio::sync::mpsc;

    use crate::options::{Options, WakeConfig};

    use super::WAKE_WORD_DISABLED_NOTICE;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Chime {
        Wake,
        Ready,
        Stop,
    }

    pub fn play_chime(_chime: Chime, _speaker_device: Option<String>) {}

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WakePhase {
        Standby,
        Active,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum WakeKind {
        Start,
        Stop,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct Detection {
        pub kind: WakeKind,
        pub phrase: String,
        pub score: f32,
    }

    #[derive(Clone, Debug)]
    pub enum WakeEvent {
        Status(String),
        Listening,
        MicLevel(f32),
        Triggered(Detection),
        Error(String),
    }

    pub struct WakeHandle {
        phase: AtomicU8,
    }

    fn encode_phase(phase: WakePhase) -> u8 {
        match phase {
            WakePhase::Standby => 0,
            WakePhase::Active => 1,
        }
    }

    fn decode_phase(value: u8) -> WakePhase {
        if value == 0 {
            WakePhase::Standby
        } else {
            WakePhase::Active
        }
    }

    impl WakeHandle {
        pub fn start(
            _config: WakeConfig,
            _mic_device: Option<String>,
            initial_phase: WakePhase,
            events: mpsc::UnboundedSender<WakeEvent>,
        ) -> Self {
            let _ = events.send(WakeEvent::Status(WAKE_WORD_DISABLED_NOTICE.to_owned()));
            Self {
                phase: AtomicU8::new(encode_phase(initial_phase)),
            }
        }

        pub fn set_phase(&self, phase: WakePhase) {
            self.phase.store(encode_phase(phase), Ordering::Relaxed);
        }

        pub fn phase(&self) -> WakePhase {
            decode_phase(self.phase.load(Ordering::Relaxed))
        }

        pub async fn stop(self) {}
    }

    pub async fn run_headless(_opts: Options) -> Result<()> {
        eprintln!("[WAKE] {WAKE_WORD_DISABLED_NOTICE}");
        bail!("{WAKE_WORD_DISABLED_NOTICE}");
    }
}

#[cfg(not(feature = "wake-word"))]
pub use stub::{Chime, Detection, WakeEvent, WakeHandle, WakeKind, WakePhase, play_chime, run_headless};

#[cfg(not(feature = "wake-word"))]
pub mod model {
    //! Lightweight metadata stub when compiled without `--features wake-word`.
    use std::path::{Path, PathBuf};

    use anyhow::Result;

    pub const MODEL_DIR_NAME: &str = "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01";

    #[derive(Clone, Debug)]
    pub struct ModelFiles {
        pub dir: PathBuf,
        pub encoder: PathBuf,
        pub decoder: PathBuf,
        pub joiner: PathBuf,
        pub bpe_model: PathBuf,
    }

    pub fn resolve_cached(_configured: Option<&Path>) -> Result<Option<ModelFiles>> {
        Ok(None)
    }
}

#[cfg(all(test, not(feature = "wake-word")))]
mod slim_tests {
    use super::*;
    use clap::Parser;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn slim_wake_handle_reports_disabled_notice_gracefully() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = WakeHandle::start(
            crate::options::WakeConfig::default(),
            None,
            WakePhase::Standby,
            tx,
        );
        assert_eq!(handle.phase(), WakePhase::Standby);
        handle.set_phase(WakePhase::Active);
        assert_eq!(handle.phase(), WakePhase::Active);

        let ev = rx.recv().await.expect("expected status event");
        match ev {
            WakeEvent::Status(msg) => {
                assert_eq!(msg, WAKE_WORD_DISABLED_NOTICE);
                assert!(msg.contains("--features wake-word"));
            }
            other => panic!("expected WakeEvent::Status, got {other:?}"),
        }

        play_chime(Chime::Wake, None);
        handle.stop().await;
    }

    #[tokio::test]
    async fn slim_wake_headless_and_model_stub_are_safe() {
        assert!(model::resolve_cached(None).unwrap().is_none());
        let opts = crate::options::Options::parse_from(["landdive"]);
        let err = run_headless(opts).await.unwrap_err();
        assert!(err.to_string().contains("--features wake-word"));
    }
}
