//! Local SAPI speech on a single persistent COM thread (`landdive-tts`).
//!
//! Preempts any in-flight utterance via `SVSFPurgeBeforeSpeak` when a newer
//! utterance or explicit `Stop` arrives, caches the active output device to
//! avoid redundant audio enumeration, and updates the atomic speaking flag.

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use anyhow::{Context, Result, anyhow};
use tokio::sync::oneshot;
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Media::Speech::{
            ISpeechObjectToken, ISpeechVoice, SVSFIsNotXML, SVSFPurgeBeforeSpeak, SVSFlagsAsync,
            SpVoice, SpeechVoiceSpeakFlags,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
    },
    core::BSTR,
};

static SPEAKING: AtomicBool = AtomicBool::new(false);

#[allow(dead_code)]
pub(super) fn is_speaking() -> bool {
    SPEAKING.load(Ordering::Acquire)
}

enum TtsCommand {
    Speak {
        text: String,
        speaker_device: Option<String>,
        reply: oneshot::Sender<Result<()>>,
    },
    Stop,
}

static TTS_TX: OnceLock<Result<mpsc::Sender<TtsCommand>, String>> = OnceLock::new();

fn tts_sender() -> Result<&'static mpsc::Sender<TtsCommand>> {
    match TTS_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<TtsCommand>();
        std::thread::Builder::new()
            .name("landdive-tts".into())
            .spawn(move || run_tts_thread(rx))
            .map(|_| tx)
            .map_err(|e| format!("Failed to spawn landdive-tts thread: {e}"))
    }) {
        Ok(tx) => Ok(tx),
        Err(msg) => Err(anyhow!("{msg}")),
    }
}

struct SpeakingResetGuard;

impl Drop for SpeakingResetGuard {
    fn drop(&mut self) {
        SPEAKING.store(false, Ordering::Release);
    }
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx on this dedicated thread.
        unsafe { CoUninitialize() };
    }
}

fn init_com_apartment() -> Result<Option<ComApartment>> {
    // SAFETY: called once on the dedicated `landdive-tts` thread.
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if initialized == RPC_E_CHANGED_MODE {
        Ok(None)
    } else {
        initialized
            .ok()
            .context("Initializing COM for Windows speech")?;
        Ok(Some(ComApartment))
    }
}

fn create_voice() -> Result<ISpeechVoice> {
    // SAFETY: COM is initialized on this thread; ISpeechVoice remains confined here.
    let voice: ISpeechVoice = unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_INPROC_SERVER) }
        .context("Creating Windows speech voice")?;
    prefer_chinese_voice(&voice);
    Ok(voice)
}

fn prefer_chinese_voice(voice: &ISpeechVoice) {
    let empty = BSTR::new();
    let Ok(voices) = (unsafe { voice.GetVoices(&empty, &empty) }) else {
        return;
    };
    let Ok(count) = (unsafe { voices.Count() }) else {
        return;
    };
    let mut best: Option<(u8, ISpeechObjectToken)> = None;
    for index in 0..count {
        let Ok(token) = (unsafe { voices.Item(index) }) else {
            continue;
        };
        let Ok(desc) = (unsafe { token.GetDescription(0) }) else {
            continue;
        };
        let lower = desc.to_string().to_ascii_lowercase();
        let rank = if lower.contains("huihui") || lower.contains("yaoyao") {
            0
        } else if lower.contains("kangkang") || lower.contains("zh-cn") || lower.contains("chinese") {
            1
        } else {
            continue;
        };
        if best.as_ref().is_none_or(|(r, _)| rank < *r) {
            best = Some((rank, token));
        }
    }
    if let Some((_, token)) = best {
        let _ = unsafe { voice.putref_Voice(&token) };
    }
}

struct ActiveSpeech {
    reply: oneshot::Sender<Result<()>>,
}

fn purge_voice(voice: &ISpeechVoice) {
    let _ = unsafe {
        voice.Speak(
            &BSTR::new(),
            SpeechVoiceSpeakFlags(SVSFlagsAsync.0 | SVSFPurgeBeforeSpeak.0),
        )
    };
}

fn apply_speaker_device(
    voice: &ISpeechVoice,
    requested: &Option<String>,
    active_device: &mut Option<String>,
) -> Result<()> {
    if requested == active_device {
        return Ok(());
    }
    match requested {
        Some(name) => {
            if select_output(voice, name)? {
                *active_device = Some(name.clone());
            } else {
                eprintln!(
                    "[LOCAL SPEECH] Saved speaker \"{name}\" unavailable, using the default output"
                );
                let _ = unsafe { voice.putref_AudioOutput(None) };
                *active_device = None;
            }
        }
        None => {
            let _ = unsafe { voice.putref_AudioOutput(None) };
            *active_device = None;
        }
    }
    Ok(())
}

fn run_tts_thread(rx: mpsc::Receiver<TtsCommand>) {
    let _speaking_guard = SpeakingResetGuard;
    let Ok(_apartment) = init_com_apartment() else {
        while let Ok(cmd) = rx.recv() {
            if let TtsCommand::Speak { reply, .. } = cmd {
                let _ = reply.send(Err(anyhow!("Initializing COM for Windows speech failed")));
            }
        }
        return;
    };

    let mut voice: Option<ISpeechVoice> = None;
    let mut active_device: Option<String> = None;
    let mut pending: Option<TtsCommand> = None;

    loop {
        let cmd = match pending.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => break,
            },
        };

        // Drain any already-queued commands so only the newest Speak/Stop wins.
        let mut latest = cmd;
        while let Ok(newer) = rx.try_recv() {
            if let TtsCommand::Speak { reply, .. } = latest {
                let _ = reply.send(Ok(()));
            }
            latest = newer;
        }

        match latest {
            TtsCommand::Stop => {
                if let Some(v) = voice.as_ref() {
                    purge_voice(v);
                }
                SPEAKING.store(false, Ordering::Release);
            }
            TtsCommand::Speak {
                text,
                speaker_device,
                reply,
            } => {
                if voice.is_none() {
                    match create_voice() {
                        Ok(v) => voice = Some(v),
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                    }
                }
                let v = voice.as_ref().expect("SAPI voice initialized");
                if let Err(e) = apply_speaker_device(v, &speaker_device, &mut active_device) {
                    let _ = reply.send(Err(e));
                    continue;
                }

                // Preempt any stale utterance immediately and speak plain text (never XML).
                let flags =
                    SpeechVoiceSpeakFlags(SVSFlagsAsync.0 | SVSFIsNotXML.0 | SVSFPurgeBeforeSpeak.0);
                if let Err(e) = unsafe { v.Speak(&BSTR::from(text.as_str()), flags) } {
                    // Reset voice on COM failure so a future request can recreate it cleanly.
                    voice = None;
                    active_device = None;
                    SPEAKING.store(false, Ordering::Release);
                    let _ = reply.send(Err(e.into()));
                    continue;
                }

                SPEAKING.store(true, Ordering::Release);
                let mut active = Some(ActiveSpeech { reply });

                loop {
                    // Check for preempting Stop / newer Speak commands every ~35ms.
                    match rx.try_recv() {
                        Ok(next_cmd) => {
                            purge_voice(v);
                            SPEAKING.store(false, Ordering::Release);
                            if let Some(done) = active.take() {
                                let _ = done.reply.send(Ok(()));
                            }
                            pending = Some(next_cmd);
                            break;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => {
                            purge_voice(v);
                            SPEAKING.store(false, Ordering::Release);
                            if let Some(done) = active.take() {
                                let _ = done.reply.send(Ok(()));
                            }
                            return;
                        }
                        Err(mpsc::TryRecvError::Empty) => {}
                    }

                    // If caller cancelled/dropped the oneshot receiver (e.g. timeout), purge promptly.
                    if active.as_ref().is_some_and(|a| a.reply.is_closed()) {
                        purge_voice(v);
                        SPEAKING.store(false, Ordering::Release);
                        break;
                    }

                    match unsafe { v.WaitUntilDone(35) } {
                        Ok(done) if done.0 != 0 => {
                            SPEAKING.store(false, Ordering::Release);
                            if let Some(done) = active.take() {
                                let _ = done.reply.send(Ok(()));
                            }
                            break;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            voice = None;
                            active_device = None;
                            SPEAKING.store(false, Ordering::Release);
                            if let Some(done) = active.take() {
                                let _ = done.reply.send(Err(e.into()));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    if let Some(v) = voice.as_ref() {
        purge_voice(v);
    }
    SPEAKING.store(false, Ordering::Release);
}

pub(super) async fn speak(text: &str, speaker_device: Option<&str>) -> Result<()> {
    let tx = tts_sender()?;
    let device = crate::audio_devices::normalize_device_name(speaker_device);
    let (reply, rx) = oneshot::channel();
    tx.send(TtsCommand::Speak {
        text: text.to_owned(),
        speaker_device: device,
        reply,
    })
    .map_err(|_| anyhow!("Windows speech worker thread is unavailable"))?;

    struct StopOnDrop;
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            stop();
        }
    }
    let cancel_guard = StopOnDrop;
    let res = rx
        .await
        .map_err(|_| anyhow!("Windows speech worker dropped reply"))?;
    std::mem::forget(cancel_guard);
    res
}

pub(super) fn stop() {
    if let Ok(tx) = tts_sender() {
        let _ = tx.send(TtsCommand::Stop);
    }
}

fn select_output(voice: &ISpeechVoice, requested: &str) -> Result<bool> {
    let empty = BSTR::new();
    let outputs = unsafe { voice.GetAudioOutputs(&empty, &empty) }?;
    for index in 0..unsafe { outputs.Count() }? {
        let output = unsafe { outputs.Item(index) }?;
        if unsafe { output.GetDescription(0) }?.to_string().trim() == requested {
            unsafe { voice.putref_AudioOutput(&output) }?;
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
fn with_voice(job: impl FnOnce(&ISpeechVoice) -> Result<()>) -> Result<()> {
    let _apartment = init_com_apartment()?;
    let voice = create_voice()?;
    job(&voice)
}

#[cfg(test)]
fn speak_label_sync(voice: &ISpeechVoice, text: &str) -> Result<()> {
    let flags = SpeechVoiceSpeakFlags(SVSFlagsAsync.0 | SVSFIsNotXML.0 | SVSFPurgeBeforeSpeak.0);
    unsafe { voice.Speak(&BSTR::from(text), flags) }?;
    while unsafe { voice.WaitUntilDone(40) }?.0 == 0 {}
    Ok(())
}

#[test]
#[ignore = "requires a Windows voice and speaker, synthesizes to a temporary WAV only"]
fn windows_speech_smoke() -> Result<()> {
    use windows::Win32::{
        Foundation::VARIANT_FALSE,
        Media::Speech::{ISpeechFileStream, SSFMCreateForWrite, SpFileStream},
    };

    let devices = crate::audio_devices::enumerate_devices();
    let requested = &devices
        .outputs
        .iter()
        .min_by_key(|d| d.is_default)
        .context("No Windows speakers")?
        .id;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("label.wav");
    with_voice(|voice| {
        assert!(!select_output(voice, "freefall-missing-speaker")?);
        assert!(select_output(voice, requested)?);
        let actual = unsafe { voice.AudioOutput()?.GetDescription(0) }?;
        assert_eq!(actual.to_string().trim(), requested);
        let file: ISpeechFileStream =
            unsafe { CoCreateInstance(&SpFileStream, None, CLSCTX_INPROC_SERVER) }?;
        unsafe {
            file.Open(
                &BSTR::from(path.to_string_lossy().as_ref()),
                SSFMCreateForWrite,
                VARIANT_FALSE,
            )?;
            voice.putref_AudioOutputStream(&file)?;
        }
        speak_label_sync(voice, "<label> café — “hello”")?;
        unsafe { file.Close() }?;
        Ok(())
    })?;
    assert!(hound::WavReader::open(path)?.duration() > 0);
    Ok(())
}

#[test]
fn tts_stop_is_safe_and_clears_speaking_flag() {
    stop();
    assert!(!is_speaking());
}
