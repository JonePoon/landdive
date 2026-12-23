//! Cross-platform 16 kHz mono microphone stream and local earcon chimes for wake-word mode.
use std::f32::consts::PI;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::audio_recovery::BackoffPolicy;

use super::fbank::SAMPLE_RATE;

/// 1600 samples = 100 ms of 16 kHz mono audio.
pub const MIC_CHUNK_SAMPLES: usize = 1_600;

/// Speech-level meter for 10 Hz (`MIC_CHUNK_SAMPLES` = 100 ms) wake-word standby audio,
/// suppressing silence, inactive phases, and negligible changes.
#[derive(Default)]
pub(crate) struct WakeLevelMeter {
    last_emitted: f32,
}

impl WakeLevelMeter {
    const MIN_DB: f32 = -50.0;
    const MAX_DB: f32 = -6.0;
    const MIN_DELTA: f32 = 0.03;

    pub(crate) fn normalized_rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum();
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        if !rms.is_finite() || rms <= 0.0 {
            return 0.0;
        }
        let db = 20.0 * rms.log10();
        if db <= Self::MIN_DB {
            return 0.0;
        }
        let raw = ((db - Self::MIN_DB) / (Self::MAX_DB - Self::MIN_DB)).clamp(0.0, 1.0);
        (raw * 100.0).round() / 100.0
    }

    pub(crate) fn push(&mut self, samples: &[f32], suppressed: bool) -> Option<f32> {
        if suppressed {
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        let level = Self::normalized_rms(samples);
        if level == 0.0 {
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        if self.last_emitted == 0.0 || (level - self.last_emitted).abs() >= Self::MIN_DELTA {
            self.last_emitted = level;
            return Some(level);
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chime {
    /// Short rising two-tone cue when the wake word triggers.
    Wake,
    /// Brief high confirmation ping when Skydive connects (`session.created`).
    Ready,
    /// Short falling two-tone cue when the stop phrase ends the session.
    Stop,
}

fn synthesize_chime(chime: Chime, rate: u32) -> Vec<i16> {
    let notes: &[(f32, u32)] = match chime {
        Chime::Wake => &[(587.33, 85), (880.0, 115)], // D5 -> A5
        Chime::Ready => &[(1046.5, 90)],              // C6
        Chime::Stop => &[(659.25, 85), (440.0, 130)], // E5 -> A4
    };
    let mut out = Vec::new();
    let amplitude = 0.16f32;
    for &(freq, ms) in notes {
        let len = (rate as usize * ms as usize) / 1000;
        let fade = (len / 5).max(1);
        for i in 0..len {
            let env = if i < fade {
                i as f32 / fade as f32
            } else if i + fade >= len {
                (len - 1 - i) as f32 / fade as f32
            } else {
                1.0
            };
            let phase = 2.0 * PI * freq * i as f32 / rate as f32;
            let sample = (phase.sin() * amplitude * env * f32::from(i16::MAX))
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
            out.push(sample);
        }
    }
    out
}

/// Play a brief non-blocking local chime. Errors are logged and ignored so
/// audio output issues never disrupt wake-word detection or session control.
pub fn play_chime(chime: Chime, speaker_device: Option<String>) {
    tokio::spawn(async move {
        if let Err(e) = play_chime_inner(chime, speaker_device).await {
            eprintln!("[WAKE] Chime playback skipped: {e:#}");
        }
    });
}

#[cfg(not(windows))]
async fn play_chime_inner(chime: Chime, speaker_device: Option<String>) -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let rate = 24_000u32;
    let samples = synthesize_chime(chime, rate);
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }

    let resolved = crate::audio_devices::resolve_linux_output_device(speaker_device.as_deref());
    if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
        eprintln!(
            "[WAKE] Saved speaker \"{requested}\" unavailable for chime; falling back to system default"
        );
    }

    let mut command = crate::process::command("pacat");
    command.args([
        "--playback",
        "--raw",
        "--format=s16le",
        "--channels=1",
        &format!("--rate={rate}"),
        "--latency-msec=60",
        "--client-name=freefall-wake-chime",
    ]);
    if let Some(dev) = resolved.device_arg() {
        command.arg(format!("--device={dev}"));
    }
    let mut proc = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting pacat for wake chime")?;

    if let Some(mut stdin) = proc.stdin.take() {
        let _ = stdin.write_all(&bytes).await;
        let _ = stdin.shutdown().await;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), proc.wait()).await;
    Ok(())
}

#[cfg(windows)]
async fn play_chime_inner(chime: Chime, speaker_device: Option<String>) -> Result<()> {
    tokio::task::spawn_blocking(move || windows_audio::play_chime_blocking(chime, speaker_device))
        .await
        .context("Windows wake chime thread panicked")?
}

/// Events emitted by [`MicStream`] to drive wake-word inference and non-fatal reconnect UI.
#[derive(Debug, PartialEq)]
pub enum MicEvent {
    /// 16 kHz mono PCM chunk in `[-1.0, 1.0]`.
    Samples(Vec<f32>),
    /// Non-fatal status update while reconnecting after device hot-plug or audio server restart.
    Reconnecting(String),
    /// Microphone stream is live (initial open or recovered after reconnect).
    Ready { recovered: bool },
    /// Terminal error after bounded retries are exhausted or on permanent unavailability.
    Failed(String),
}

#[cfg(windows)]
#[derive(Debug)]
enum MicStatus {
    Reconnecting(String),
    Ready { recovered: bool },
    Failed(String),
}

#[cfg(not(windows))]
fn is_permanent_spawn_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

/// 16 kHz mono microphone capture stream with automatic bounded reconnection and
/// immediate cancellation on drop or token cancel.
pub struct MicStream {
    #[cfg(not(windows))]
    events_rx: mpsc::Receiver<MicEvent>,
    #[cfg(windows)]
    samples_rx: mpsc::Receiver<Vec<f32>>,
    #[cfg(windows)]
    status_rx: mpsc::UnboundedReceiver<MicStatus>,
    #[cfg(windows)]
    samples_open: bool,
    #[cfg(windows)]
    status_open: bool,
    cancel: CancellationToken,
    #[cfg(not(windows))]
    task: Option<tokio::task::JoinHandle<()>>,
    #[cfg(windows)]
    stop: std::sync::mpsc::Sender<crate::audio_recovery::SupervisorEvent>,
    #[cfg(windows)]
    cancel_watch: tokio::task::JoinHandle<()>,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MicStream {
    #[cfg(not(windows))]
    pub fn open(mic_device: Option<&str>, cancel: CancellationToken) -> Result<Self> {
        let device = mic_device.map(str::to_owned);
        Self::open_with_spawner(cancel, BackoffPolicy::WAKE, move || {
            spawn_wake_pacat_for(device.as_deref())
        })
    }

    #[cfg(not(windows))]
    fn open_with_spawner<F>(
        cancel: CancellationToken,
        policy: BackoffPolicy,
        mut spawner: F,
    ) -> Result<Self>
    where
        F: FnMut() -> Result<tokio::process::Child> + Send + 'static,
    {
        use crate::audio_recovery::{RetryDecision, RetryState};
        use std::time::Instant;
        use tokio::io::AsyncReadExt;

        let (initial_child, initial_err) = match spawner() {
            Ok(child) => (Some(child), None),
            Err(err) if is_permanent_spawn_error(&err) => return Err(err),
            Err(err) => (None, Some(err)),
        };

        let (events_tx, events_rx) = mpsc::channel::<MicEvent>(16);
        let cancel_bg = cancel.clone();

        let task = tokio::spawn(async move {
            let mut retry = RetryState::new(policy);
            let mut recovering = false;
            let mut announced_ready = false;
            let mut pending_child = initial_child;
            let mut pending_err = initial_err;
            let mut raw = vec![0u8; MIC_CHUNK_SAMPLES * 2];

            loop {
                if cancel_bg.is_cancelled() || events_tx.is_closed() {
                    break;
                }

                let child = if let Some(err) = pending_err.take() {
                    Err(err)
                } else if let Some(child) = pending_child.take() {
                    Ok(child)
                } else {
                    spawner()
                };

                let mut child = match child {
                    Ok(child) => child,
                    Err(err) => {
                        if is_permanent_spawn_error(&err) {
                            let _ = events_tx
                                .send(MicEvent::Failed(format!(
                                    "Wake-word microphone unavailable: {err:#}"
                                )))
                                .await;
                            break;
                        }
                        match retry.on_failure(Instant::now()) {
                            RetryDecision::Retry {
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                recovering = true;
                                announced_ready = false;
                                eprintln!(
                                    "[WAKE] Microphone open failed ({err:#}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                );
                                let _ = events_tx.send(MicEvent::Reconnecting(format!(
                                    "Microphone unavailable — reconnecting ({attempt}/{max_retries})…"
                                ))).await;
                                tokio::select! {
                                    biased;
                                    _ = cancel_bg.cancelled() => break,
                                    _ = tokio::time::sleep(delay) => {}
                                }
                                continue;
                            }
                            RetryDecision::Exhausted { attempts } => {
                                eprintln!(
                                    "[WAKE] Microphone recovery exhausted after {attempts} attempts: {err:#}"
                                );
                                let _ = events_tx.send(MicEvent::Failed(format!(
                                    "Wake-word microphone unavailable after {attempts} reconnect attempts: {err:#}"
                                ))).await;
                                break;
                            }
                        }
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    let _ = events_tx
                        .send(MicEvent::Failed(
                            "Missing pacat stdout for wake-word microphone".into(),
                        ))
                        .await;
                    break;
                };

                retry.mark_connected(Instant::now());

                let read_err = loop {
                    let read_res = tokio::select! {
                        biased;
                        _ = cancel_bg.cancelled() => {
                            drop(stdout);
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return;
                        }
                        res = stdout.read_exact(&mut raw) => res,
                    };
                    match read_res {
                        Ok(_) => {
                            retry.mark_activity(Instant::now());
                            if !announced_ready {
                                announced_ready = true;
                                let was_recovering = recovering;
                                recovering = false;
                                if was_recovering {
                                    eprintln!(
                                        "[WAKE] Microphone recovered — resuming wake-word listener"
                                    );
                                }
                                let _ = events_tx
                                    .send(MicEvent::Ready {
                                        recovered: was_recovering,
                                    })
                                    .await;
                            }
                            let samples: Vec<f32> = raw
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32768.0)
                                .collect();
                            tokio::select! {
                                biased;
                                _ = cancel_bg.cancelled() => {
                                    drop(stdout);
                                    let _ = child.kill().await;
                                    let _ = child.wait().await;
                                    return;
                                }
                                res = events_tx.send(MicEvent::Samples(samples)) => {
                                    if res.is_err() {
                                        drop(stdout);
                                        let _ = child.kill().await;
                                        let _ = child.wait().await;
                                        return;
                                    }
                                }
                            }
                        }
                        Err(e) => break e,
                    }
                };

                drop(stdout);
                let _ = child.kill().await;
                let _ = child.wait().await;

                if cancel_bg.is_cancelled() || events_tx.is_closed() {
                    break;
                }

                match retry.on_failure(Instant::now()) {
                    RetryDecision::Retry {
                        attempt,
                        max_retries,
                        delay,
                    } => {
                        recovering = true;
                        announced_ready = false;
                        eprintln!(
                            "[WAKE] Microphone stream disconnected ({read_err}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                            delay.as_millis()
                        );
                        let _ = events_tx
                            .send(MicEvent::Reconnecting(format!(
                                "Microphone disconnected — reconnecting ({attempt}/{max_retries})…"
                            )))
                            .await;
                        tokio::select! {
                            biased;
                            _ = cancel_bg.cancelled() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    RetryDecision::Exhausted { attempts } => {
                        eprintln!(
                            "[WAKE] Microphone recovery exhausted after {attempts} attempts: {read_err}"
                        );
                        let _ = events_tx.send(MicEvent::Failed(format!(
                            "Wake-word microphone stream failed after {attempts} reconnect attempts: {read_err}"
                        ))).await;
                        break;
                    }
                }
            }
        });

        Ok(Self {
            events_rx,
            cancel,
            task: Some(task),
        })
    }

    #[cfg(windows)]
    pub fn open(mic_device: Option<&str>, cancel: CancellationToken) -> Result<Self> {
        windows_audio::open_mic(mic_device.map(str::to_owned), cancel, BackoffPolicy::WAKE)
    }

    #[cfg(not(windows))]
    pub async fn next_event(&mut self) -> Option<MicEvent> {
        self.events_rx.recv().await
    }

    #[cfg(windows)]
    pub async fn next_event(&mut self) -> Option<MicEvent> {
        while self.status_open || self.samples_open {
            tokio::select! {
                biased;
                st = self.status_rx.recv(), if self.status_open => match st {
                    Some(MicStatus::Reconnecting(msg)) => return Some(MicEvent::Reconnecting(msg)),
                    Some(MicStatus::Ready { recovered }) => return Some(MicEvent::Ready { recovered }),
                    Some(MicStatus::Failed(msg)) => return Some(MicEvent::Failed(msg)),
                    None => self.status_open = false,
                },
                chunk = self.samples_rx.recv(), if self.samples_open => match chunk {
                    Some(samples) => return Some(MicEvent::Samples(samples)),
                    None => self.samples_open = false,
                },
            }
        }
        None
    }
}

#[cfg(not(windows))]
fn spawn_wake_pacat_for(mic_device: Option<&str>) -> Result<tokio::process::Child> {
    use std::process::Stdio;
    let resolved = crate::audio_devices::resolve_linux_input_device(mic_device);
    if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
        eprintln!(
            "[WAKE] Saved microphone \"{requested}\" unavailable; falling back to system default"
        );
    }
    let mut command = crate::process::command("pacat");
    command.args([
        "--record",
        "--raw",
        "--format=s16le",
        &format!("--rate={SAMPLE_RATE}"),
        "--channels=1",
        "--latency-msec=80",
        "--client-name=freefall-wake",
    ]);
    if let Some(dev) = resolved.device_arg() {
        command.arg(format!("--device={dev}"));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting pacat for wake-word microphone")
}

#[cfg(not(windows))]
impl Drop for MicStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(windows)]
impl Drop for MicStream {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.cancel_watch.abort();
        let _ = self.stop.send(crate::audio_recovery::SupervisorEvent::Stop);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(windows)]
mod windows_audio {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex as StdMutex,
            atomic::{AtomicBool, Ordering},
            mpsc as std_mpsc,
        },
        thread,
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result, anyhow};
    use cpal::{
        FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
        traits::{DeviceTrait, HostTrait, StreamTrait},
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::audio_recovery::{
        ActiveStream, ActivityHeartbeat, ActivityWatchdog, BackoffPolicy, OpenFailure,
        RecoveryAction, SupervisorEvent, SupervisorNotice, classify_cpal_error,
        run_blocking_supervisor,
    };

    use super::{Chime, MIC_CHUNK_SAMPLES, MicStatus, MicStream, SAMPLE_RATE, synthesize_chime};

    struct LinearResampler {
        step: f64,
        pos: f64,
        prev: f32,
        initialized: bool,
    }

    impl LinearResampler {
        fn new(in_rate: u32, out_rate: u32) -> Self {
            Self {
                step: f64::from(in_rate) / f64::from(out_rate),
                pos: 0.0,
                prev: 0.0,
                initialized: false,
            }
        }

        fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
            if input.is_empty() {
                return;
            }
            if (self.step - 1.0).abs() < 1e-6 {
                out.extend_from_slice(input);
                return;
            }
            if !self.initialized {
                self.prev = input[0];
                self.initialized = true;
            }
            let n = input.len() as f64;
            while self.pos < n {
                let idx = self.pos.floor() as isize;
                let frac = (self.pos - idx as f64) as f32;
                let s0 = if idx <= 0 {
                    self.prev
                } else {
                    input[(idx - 1) as usize]
                };
                let s1 = input[idx.clamp(0, input.len() as isize - 1) as usize];
                out.push(s0 + (s1 - s0) * frac);
                self.pos += self.step;
            }
            self.pos -= n;
            self.prev = *input.last().unwrap();
        }
    }

    fn mix_to_mono_f32<T>(data: &[T], channels: usize, out: &mut Vec<f32>)
    where
        T: Sample,
        f32: FromSample<T>,
    {
        out.clear();
        let ch = channels.max(1);
        for frame in data.chunks(ch) {
            let sum: f32 = frame.iter().map(|&s| f32::from_sample(s)).sum();
            out.push((sum / frame.len() as f32).clamp(-1.0, 1.0));
        }
    }

    fn build_mic_stream<T: SizedSample>(
        device: &cpal::Device,
        config: StreamConfig,
        mut push_mono: impl FnMut(&[f32]) + Send + 'static,
        err_fn: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<cpal::Stream, cpal::Error>
    where
        f32: FromSample<T>,
    {
        let channels = usize::from(config.channels);
        let mut mono = Vec::new();
        device.build_input_stream(
            config,
            move |data: &[T], _| {
                mix_to_mono_f32(data, channels, &mut mono);
                push_mono(&mono);
            },
            err_fn,
            None,
        )
    }

    #[test]
    fn wake_downmix_accepts_the_same_sample_types_as_session_capture() {
        fn check<T: SizedSample + FromSample<i16>>()
        where
            f32: FromSample<T>,
        {
            let input = [16384i16, -16384, 8192, 24576, -24576, -8192].map(T::from_sample);
            let mut mono = vec![1.0];
            mix_to_mono_f32(&input, 2, &mut mono);
            assert_eq!(mono, [0.0, 0.5, -0.5]);
        }
        check::<f32>();
        check::<f64>();
        check::<i16>();
        check::<u16>();
        check::<cpal::I24>();
        check::<i32>();
        check::<i64>();
        check::<u8>();
    }

    fn device_label(device: &cpal::Device) -> String {
        device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "default".into())
    }

    fn open_cpal_failure(context: &str, err: cpal::Error) -> OpenFailure {
        OpenFailure {
            action: classify_cpal_error(&err),
            detail: format!("{context}: {err}"),
        }
    }

    pub fn open_mic(
        mic_device: Option<String>,
        cancel: CancellationToken,
        policy: BackoffPolicy,
    ) -> Result<MicStream> {
        let (samples_tx, samples_rx) = mpsc::channel::<Vec<f32>>(16);
        let (status_tx, status_rx) = mpsc::unbounded_channel::<MicStatus>();
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
        let (ctrl_tx, ctrl_rx) = std_mpsc::channel::<SupervisorEvent>();

        let stop_tx = ctrl_tx.clone();
        let cancel_tx = ctrl_tx.clone();
        let cancel_bg = cancel.clone();
        let cancel_watch = tokio::spawn(async move {
            cancel_bg.cancelled().await;
            let _ = cancel_tx.send(SupervisorEvent::Stop);
        });

        let thread = thread::Builder::new()
            .name("wake-wasapi-mic".into())
            .spawn(move || {
                let epoch = Instant::now();
                let mut ready_tx = Some(ready_tx);

                let open_stream = |generation: u64| -> Result<ActiveStream<cpal::Stream>, OpenFailure> {
                    let host = cpal::default_host();
                    let (device, resolved) = crate::audio_devices::pick_cpal_input_device(
                        &host,
                        mic_device.as_deref(),
                    );
                    if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } =
                        &resolved
                    {
                        eprintln!(
                            "[WAKE] Saved microphone \"{requested}\" unavailable; falling back to system default"
                        );
                    }
                    let device = device.ok_or_else(|| OpenFailure {
                        action: RecoveryAction::Reconnect,
                        detail: "No default Windows microphone found".into(),
                    })?;
                    let label = device_label(&device);
                    let supported = device
                        .default_input_config()
                        .map_err(|e| open_cpal_failure("Reading Windows microphone config", e))?;
                    let channels = usize::from(supported.channels());
                    let in_rate = supported.sample_rate();
                    let sample_format = supported.sample_format();
                    let config: StreamConfig = supported.into();

                    let mut resampler = LinearResampler::new(in_rate, SAMPLE_RATE);
                    let mut pending = Vec::new();
                    let tx_cb = samples_tx.clone();
                    let heartbeat = ActivityHeartbeat::new(epoch);
                    let hb_cb = heartbeat.clone();
                    let active_sent = Arc::new(AtomicBool::new(false));
                    let ctrl_active = ctrl_tx.clone();
                    let ctrl_err = ctrl_tx.clone();

                    let err_fn = move |err: cpal::Error| {
                        let action = classify_cpal_error(&err);
                        if action == RecoveryAction::Ignore {
                            eprintln!("[WAKE] WASAPI mic notice ({:?}): {err}", err.kind());
                            return;
                        }
                        let _ = ctrl_err.send(SupervisorEvent::StreamError {
                            generation,
                            action,
                            detail: format!("{:?}: {err}", err.kind()),
                        });
                    };

                    let push_mono = move |mono: &[f32]| {
                        hb_cb.mark();
                        if !active_sent.load(Ordering::Relaxed)
                            && !active_sent.swap(true, Ordering::AcqRel)
                        {
                            let _ = ctrl_active.send(SupervisorEvent::Active { generation });
                        }
                        resampler.push(mono, &mut pending);
                        while pending.len() >= MIC_CHUNK_SAMPLES {
                            let chunk: Vec<f32> = pending.drain(..MIC_CHUNK_SAMPLES).collect();
                            let _ = tx_cb.try_send(chunk);
                        }
                    };

                    let stream = match sample_format {
                        SampleFormat::F32 => build_mic_stream::<f32>(&device, config, push_mono, err_fn),
                        SampleFormat::F64 => build_mic_stream::<f64>(&device, config, push_mono, err_fn),
                        SampleFormat::I16 => build_mic_stream::<i16>(&device, config, push_mono, err_fn),
                        SampleFormat::U16 => build_mic_stream::<u16>(&device, config, push_mono, err_fn),
                        SampleFormat::I24 => build_mic_stream::<cpal::I24>(&device, config, push_mono, err_fn),
                        SampleFormat::I32 => build_mic_stream::<i32>(&device, config, push_mono, err_fn),
                        SampleFormat::I64 => build_mic_stream::<i64>(&device, config, push_mono, err_fn),
                        SampleFormat::U8 => build_mic_stream::<u8>(&device, config, push_mono, err_fn),
                        other => {
                            return Err(OpenFailure {
                                action: RecoveryAction::Reconnect,
                                detail: format!(
                                    "Unsupported WASAPI input sample format: {other:?}"
                                ),
                            });
                        }
                    }
                    .map_err(|e| open_cpal_failure("Opening Windows microphone for wake-word", e))?;

                    stream
                        .play()
                        .map_err(|e| open_cpal_failure("Starting Windows wake-word microphone", e))?;

                    Ok(ActiveStream {
                        stream,
                        label: format!("{label} ({in_rate} Hz, {channels} ch)"),
                        heartbeat,
                    })
                };

                let _ = run_blocking_supervisor(
                    policy,
                    ActivityWatchdog::DEFAULT_STALL_TIMEOUT,
                    &ctrl_rx,
                    open_stream,
                    |notice| match notice {
                        SupervisorNotice::Opened { label, recovered } => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Ok(()));
                            }
                            if !recovered {
                                eprintln!("[WAKE] WASAPI mic opened on {label}");
                            }
                        }
                        SupervisorNotice::Active { label, recovered } => {
                            if recovered {
                                eprintln!(
                                    "[WAKE] WASAPI mic recovered on {label} — resuming wake-word listener"
                                );
                            }
                            let _ = status_tx.send(MicStatus::Ready { recovered });
                        }
                        SupervisorNotice::Reconnecting {
                            reason,
                            attempt,
                            max_retries,
                            delay,
                        } => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Ok(()));
                            }
                            eprintln!(
                                "[WAKE] WASAPI mic disconnected ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                delay.as_millis()
                            );
                            let _ = status_tx.send(MicStatus::Reconnecting(format!(
                                "Microphone disconnected — reconnecting ({attempt}/{max_retries})…"
                            )));
                        }
                        SupervisorNotice::Failed(msg) => {
                            eprintln!("[WAKE] WASAPI mic failed: {msg}");
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Err(anyhow!("Wake-word microphone failed: {msg}")));
                            } else {
                                let _ = status_tx.send(MicStatus::Failed(format!(
                                    "Wake-word microphone failed: {msg}"
                                )));
                            }
                        }
                    },
                );

                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Ok(()));
                }
            })
            .context("Spawning Windows wake-word microphone thread")?;

        if let Err(err) = ready_rx
            .recv()
            .context("Windows wake-word microphone thread exited unexpectedly")?
        {
            cancel_watch.abort();
            let _ = stop_tx.send(SupervisorEvent::Stop);
            let _ = thread.join();
            return Err(err);
        }

        Ok(MicStream {
            samples_rx,
            status_rx,
            samples_open: true,
            status_open: true,
            cancel,
            stop: stop_tx,
            cancel_watch,
            thread: Some(thread),
        })
    }

    pub fn play_chime_blocking(chime: Chime, speaker_device: Option<String>) -> Result<()> {
        let host = cpal::default_host();
        let (device, resolved) =
            crate::audio_devices::pick_cpal_output_device(&host, speaker_device.as_deref());
        if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
            eprintln!(
                "[WAKE] Saved speaker \"{requested}\" unavailable for chime; falling back to system default"
            );
        }
        let device = device.context("No Windows audio output device")?;
        let play_on = |dev: &cpal::Device| -> Result<()> {
            let supported = dev
                .default_output_config()
                .context("Reading Windows speaker config")?;
            let channels = usize::from(supported.channels()).max(1);
            let out_rate = supported.sample_rate();
            let sample_format = supported.sample_format();
            let config: StreamConfig = supported.into();

            let mono = synthesize_chime(chime, out_rate);
            let duration_ms = ((mono.len() as u64 * 1000) / u64::from(out_rate)).max(50);
            let mut expanded = VecDeque::with_capacity(mono.len() * channels);
            for s in mono {
                for _ in 0..channels {
                    expanded.push_back(s);
                }
            }
            let queue = Arc::new(StdMutex::new(expanded));
            let err_fn = |_| {};

            fn fill<T: Sample + FromSample<i16>>(out: &mut [T], q: &StdMutex<VecDeque<i16>>) {
                let mut guard = q.lock().ok();
                for slot in out.iter_mut() {
                    let sample = guard.as_mut().and_then(|d| d.pop_front()).unwrap_or(0);
                    *slot = T::from_sample(sample);
                }
            }

            fn build_chime_stream<T: SizedSample + FromSample<i16>>(
                dev: &cpal::Device,
                config: StreamConfig,
                queue: Arc<StdMutex<VecDeque<i16>>>,
                err_fn: impl FnMut(cpal::Error) + Send + 'static,
            ) -> std::result::Result<cpal::Stream, cpal::Error> {
                dev.build_output_stream(
                    config,
                    move |data: &mut [T], _| fill(data, &queue),
                    err_fn,
                    None,
                )
            }

            let stream = match sample_format {
                SampleFormat::F32 => build_chime_stream::<f32>(dev, config, queue, err_fn),
                SampleFormat::F64 => build_chime_stream::<f64>(dev, config, queue, err_fn),
                SampleFormat::I16 => build_chime_stream::<i16>(dev, config, queue, err_fn),
                SampleFormat::U16 => build_chime_stream::<u16>(dev, config, queue, err_fn),
                SampleFormat::I24 => build_chime_stream::<cpal::I24>(dev, config, queue, err_fn),
                SampleFormat::I32 => build_chime_stream::<i32>(dev, config, queue, err_fn),
                SampleFormat::I64 => build_chime_stream::<i64>(dev, config, queue, err_fn),
                SampleFormat::U8 => build_chime_stream::<u8>(dev, config, queue, err_fn),
                other => {
                    return Err(anyhow!(
                        "Unsupported WASAPI output sample format: {other:?}"
                    ));
                }
            }
            .context("Opening Windows chime speaker stream")?;
            stream.play().context("Playing Windows wake chime")?;
            thread::sleep(Duration::from_millis(duration_ms + 80));
            Ok(())
        };

        match play_on(&device) {
            Ok(()) => Ok(()),
            Err(err) if matches!(resolved, crate::audio_devices::ResolvedDevice::Selected(_)) => {
                let fallback = host
                    .default_output_device()
                    .context("No default Windows audio output device")?;
                play_on(&fallback).map_err(|_| err)
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chimes_synthesize_nonempty_bounded_pcm() {
        for chime in [Chime::Wake, Chime::Ready, Chime::Stop] {
            let samples = synthesize_chime(chime, 24_000);
            assert!(samples.len() > 1500);
            assert!(samples.iter().any(|&s| s.abs() > 1000));
            assert!(samples.iter().all(|&s| s.abs() <= 10_000));
        }
    }
    #[test]
    fn wake_level_meter_suppresses_silence_and_active_phase() {
        let mut meter = WakeLevelMeter::default();
        let silent = vec![0.0f32; MIC_CHUNK_SAMPLES];
        let noise = vec![0.0015f32; MIC_CHUNK_SAMPLES]; // ~-56 dBFS
        let soft = vec![0.03f32; MIC_CHUNK_SAMPLES]; // ~-30 dBFS
        let loud = vec![0.30f32; MIC_CHUNK_SAMPLES]; // ~-10 dBFS

        assert_eq!(meter.push(&silent, false), None);
        assert_eq!(meter.push(&noise, false), None);

        let soft_level = meter.push(&soft, false).expect("soft speech emits");
        assert!(soft_level > 0.3 && soft_level < 0.7, "soft={soft_level}");
        assert_eq!(meter.push(&soft, false), None);

        let loud_level = meter.push(&loud, false).expect("loud speech emits");
        assert!(loud_level > soft_level && loud_level <= 1.0);

        // Entering Active phase suppresses standby metering and emits 0.0 once.
        assert_eq!(meter.push(&loud, true), Some(0.0));
        assert_eq!(meter.push(&loud, true), None);

        // Returning to standby with silence emits nothing.
        assert_eq!(meter.push(&silent, false), None);

        // Speech followed by silence emits 0.0 once, then suppresses.
        assert!(meter.push(&soft, false).is_some());
        assert_eq!(meter.push(&silent, false), Some(0.0));
        assert_eq!(meter.push(&silent, false), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wake_mic_passes_selected_device_and_falls_back_when_unplugged() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("FREEFALL_FAKE_WAKE_AUDIO").is_none() {
            let dir = tempfile::tempdir()?;
            let pactl = dir.path().join("pactl");
            std::fs::write(
                &pactl,
                r#"#!/bin/sh
case "$*" in
    "list short sources")
        printf '1\talsa_input.usb-Mic\tPipeWire\ts16le 1ch 16000Hz\tRUNNING\n'
        ;;
    *) exit 1 ;;
esac
"#,
            )?;
            std::fs::set_permissions(&pactl, std::fs::Permissions::from_mode(0o700))?;

            let pacat = dir.path().join("pacat");
            std::fs::write(
                &pacat,
                r#"#!/bin/sh
printf '%s\n' "$*" >> wake-pacat.args
"$CAT" chunk.pcm
"#,
            )?;
            std::fs::set_permissions(&pacat, std::fs::Permissions::from_mode(0o700))?;
            std::fs::write(
                dir.path().join("chunk.pcm"),
                vec![0u8; MIC_CHUNK_SAMPLES * 2],
            )?;

            let status = tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "wake::audio::tests::wake_mic_passes_selected_device_and_falls_back_when_unplugged",
                ])
                .env_clear()
                .env("FREEFALL_FAKE_WAKE_AUDIO", dir.path())
                .env("PATH", dir.path())
                .env(
                    "CAT",
                    crate::options::executable("cat").context("missing cat")?,
                )
                .current_dir(dir.path())
                .status()
                .await?;
            anyhow::ensure!(status.success(), "isolated wake audio test failed");
            return Ok(());
        }

        let mut selected = MicStream::open(Some("alsa_input.usb-Mic"), CancellationToken::new())?;
        let mut got_selected = None;
        while let Some(ev) = selected.next_event().await {
            if let MicEvent::Samples(c) = ev {
                got_selected = Some(c.len());
                break;
            }
        }
        assert_eq!(got_selected, Some(MIC_CHUNK_SAMPLES));
        drop(selected);

        let mut fallback = MicStream::open(Some("alsa_input.unplugged"), CancellationToken::new())?;
        let mut got_fallback = None;
        while let Some(ev) = fallback.next_event().await {
            if let MicEvent::Samples(c) = ev {
                got_fallback = Some(c.len());
                break;
            }
        }
        assert_eq!(got_fallback, Some(MIC_CHUNK_SAMPLES));
        drop(fallback);

        let logged = std::fs::read_to_string("wake-pacat.args")?;
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("--device=alsa_input.usb-Mic"));
        assert!(!lines[1].contains("--device="));
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn wake_mic_recovers_with_status_updates_and_resumes_samples() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("fake-pacat.sh");
        let pcm_path = dir.path().join("chunk.pcm");
        let marker = dir.path().join("fail-once");
        let samples: Vec<u8> = (0..MIC_CHUNK_SAMPLES)
            .flat_map(|_| 8_192i16.to_le_bytes())
            .collect();
        std::fs::write(&pcm_path, &samples)?;
        std::fs::write(&marker, "")?;
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif test -e \"{marker}\"; then rm -f \"{marker}\"; exit 1; fi\nwhile cat \"{pcm}\"; do sleep 0.02; done\n",
                marker = marker.display(),
                pcm = pcm_path.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

        let policy = BackoffPolicy {
            initial_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(60),
            max_retries: 3,
            stable_reset: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let script_bg = script.clone();
        let mut mic = MicStream::open_with_spawner(cancel.clone(), policy, move || {
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning fake wake pacat")
        })?;

        let mut saw_reconnecting = false;
        let mut saw_recovered_ready = false;
        let mut saw_samples = false;

        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = mic.next_event().await {
                match ev {
                    MicEvent::Reconnecting(msg) => {
                        assert!(msg.contains("reconnecting"), "{msg}");
                        saw_reconnecting = true;
                    }
                    MicEvent::Ready { recovered } => {
                        if saw_reconnecting {
                            assert!(recovered);
                            saw_recovered_ready = true;
                        }
                    }
                    MicEvent::Samples(chunk) => {
                        assert_eq!(chunk.len(), MIC_CHUNK_SAMPLES);
                        assert!((chunk[0] - 0.25).abs() < 0.01);
                        saw_samples = true;
                        if saw_recovered_ready {
                            break;
                        }
                    }
                    MicEvent::Failed(err) => panic!("unexpected failure: {err}"),
                }
            }
        })
        .await?;

        assert!(saw_reconnecting, "expected non-fatal reconnecting status");
        assert!(saw_recovered_ready, "expected Ready {{ recovered: true }}");
        assert!(saw_samples, "expected audio samples after reconnect");

        cancel.cancel();
        drop(mic);
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn wake_mic_recovers_after_mid_stream_hotplug_disconnect() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("hotplug-pacat.sh");
        let pcm1_path = dir.path().join("mic1.pcm");
        let pcm2_path = dir.path().join("mic2.pcm");
        let marker = dir.path().join("first-device");
        let mic1: Vec<u8> = (0..MIC_CHUNK_SAMPLES)
            .flat_map(|_| 4_096i16.to_le_bytes())
            .collect();
        let mic2: Vec<u8> = (0..MIC_CHUNK_SAMPLES)
            .flat_map(|_| 12_288i16.to_le_bytes())
            .collect();
        std::fs::write(&pcm1_path, &mic1)?;
        std::fs::write(&pcm2_path, &mic2)?;
        std::fs::write(&marker, "")?;
        // First device emits one chunk then disconnects (EOF), simulating headset unplug;
        // second spawn streams from the replacement device.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif test -e \"{marker}\"; then rm -f \"{marker}\"; cat \"{pcm1}\"; exit 0; fi\nwhile cat \"{pcm2}\"; do sleep 0.02; done\n",
                marker = marker.display(),
                pcm1 = pcm1_path.display(),
                pcm2 = pcm2_path.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

        let policy = BackoffPolicy {
            initial_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(60),
            max_retries: 3,
            stable_reset: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let script_bg = script.clone();
        let mut mic = MicStream::open_with_spawner(cancel.clone(), policy, move || {
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning hotplug wake pacat")
        })?;

        let mut stages = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = mic.next_event().await {
                match ev {
                    MicEvent::Ready { recovered: false } => stages.push("initial_ready"),
                    MicEvent::Samples(chunk) if (chunk[0] - 0.125).abs() < 0.01 => {
                        if !stages.contains(&"mic1_samples") {
                            stages.push("mic1_samples");
                        }
                    }
                    MicEvent::Reconnecting(_) => stages.push("reconnecting"),
                    MicEvent::Ready { recovered: true } => stages.push("recovered_ready"),
                    MicEvent::Samples(chunk) if (chunk[0] - 0.375).abs() < 0.01 => {
                        stages.push("mic2_samples");
                        break;
                    }
                    MicEvent::Failed(err) => panic!("unexpected failure: {err}"),
                    _ => {}
                }
            }
        })
        .await?;

        assert_eq!(
            stages,
            vec![
                "initial_ready",
                "mic1_samples",
                "reconnecting",
                "recovered_ready",
                "mic2_samples"
            ]
        );
        cancel.cancel();
        drop(mic);
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn wake_mic_exhausts_bounded_retries_on_permanent_failure() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("always-fail.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

        let policy = BackoffPolicy {
            initial_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(20),
            max_retries: 2,
            stable_reset: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let script_bg = script.clone();
        let mut mic = MicStream::open_with_spawner(cancel, policy, move || {
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning failing wake pacat")
        })?;

        let mut reconnects = 0usize;
        let mut failure = None;
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = mic.next_event().await {
                match ev {
                    MicEvent::Reconnecting(_) => reconnects += 1,
                    MicEvent::Failed(msg) => {
                        failure = Some(msg);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await?;

        assert_eq!(reconnects, 2);
        assert!(
            failure
                .as_deref()
                .is_some_and(|m| m.contains("after 2 reconnect attempts")),
            "unexpected failure: {failure:?}"
        );
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn wake_mic_cancels_immediately_during_backoff() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("always-fail.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))?;

        let policy = BackoffPolicy {
            initial_delay: Duration::from_secs(30),
            max_delay: Duration::from_secs(60),
            max_retries: 5,
            stable_reset: Duration::from_secs(5),
        };
        let cancel = CancellationToken::new();
        let script_bg = script.clone();
        let mut mic = MicStream::open_with_spawner(cancel.clone(), policy, move || {
            crate::process::command(&script_bg)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning failing wake pacat")
        })?;

        // Wait until the stream enters its long reconnect backoff.
        let ev = tokio::time::timeout(Duration::from_secs(2), mic.next_event()).await?;
        assert!(matches!(ev, Some(MicEvent::Reconnecting(_))), "{ev:?}");

        let started = Instant::now();
        cancel.cancel();
        let end = tokio::time::timeout(Duration::from_secs(1), mic.next_event()).await?;
        assert!(end.is_none(), "expected clean EOF on cancel, got {end:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation hung in reconnect backoff"
        );
        Ok(())
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn wake_mic_fails_immediately_when_binary_is_missing() {
        let cancel = CancellationToken::new();
        let res = MicStream::open_with_spawner(cancel, BackoffPolicy::WAKE, || {
            crate::process::command("/nonexistent/freefall-missing-pacat")
                .spawn()
                .context("spawning missing pacat")
        });
        assert!(res.is_err());
    }
}
