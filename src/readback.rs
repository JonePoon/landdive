//! Optional local speech for labels only. App text is never read aloud.
use std::time::{Duration, Instant};

use anyhow::Result;
#[cfg(not(windows))]
use anyhow::ensure;
use tokio::{sync::watch, task::JoinHandle, time::timeout};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::speak;

#[cfg(not(windows))]
static SPEAKING_NON_WINDOWS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Returns `true` while the native local TTS engine is actively speaking.
/// Exposed for future echo-gating / mic suppression during readback.
#[allow(dead_code)]
pub fn is_speaking() -> bool {
    #[cfg(windows)]
    {
        windows::is_speaking()
    }
    #[cfg(not(windows))]
    {
        SPEAKING_NON_WINDOWS.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Immediately interrupt any active local speech playback.
pub fn stop_speaking() {
    #[cfg(windows)]
    {
        windows::stop();
    }
    #[cfg(not(windows))]
    {
        SPEAKING_NON_WINDOWS.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(not(windows))]
async fn pipe(program: &str, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    use crate::process::command;
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let mut proc = command(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = proc.stdin.take().unwrap();
    let (output, ()) = tokio::try_join!(proc.wait_with_output(), async move {
        stdin.write_all(input).await?;
        stdin.shutdown().await
    })?;
    ensure!(
        output.status.success(),
        "{program} exited with {}",
        output.status
    );
    Ok(output.stdout)
}

#[cfg(not(windows))]
async fn speak(text: &str, speaker_device: Option<&str>) -> Result<()> {
    struct ResetFlag;
    impl Drop for ResetFlag {
        fn drop(&mut self) {
            SPEAKING_NON_WINDOWS.store(false, std::sync::atomic::Ordering::Release);
        }
    }
    SPEAKING_NON_WINDOWS.store(true, std::sync::atomic::Ordering::Release);
    let _reset = ResetFlag;

    let wav = pipe("espeak-ng", &["--stdin", "--stdout"], text.as_bytes()).await?;
    let reader = hound::WavReader::new(std::io::Cursor::new(&wav))?;
    let spec = reader.spec();
    ensure!(
        spec.channels == 1 && spec.bits_per_sample == 16,
        "Unexpected speech audio format"
    );
    let offset = reader.into_inner().position() as usize;
    let rate_arg = format!("--rate={}", spec.sample_rate);
    let resolved = crate::audio_devices::resolve_linux_output_device(speaker_device);
    if let crate::audio_devices::ResolvedDevice::FallbackToDefault { requested } = &resolved {
        eprintln!(
            "[LOCAL SPEECH] Saved speaker \"{requested}\" unavailable; falling back to system default"
        );
    }
    let device_arg = resolved.device_arg().map(|dev| format!("--device={dev}"));
    let mut args = vec![
        "--playback",
        "--raw",
        "--format=s16le",
        "--channels=1",
        rate_arg.as_str(),
        "--latency-msec=75",
        "--client-name=freefall-readback",
    ];
    if let Some(dev) = device_arg.as_deref() {
        args.push(dev);
    }
    pipe("pacat", &args, &wav[offset..]).await?;
    Ok(())
}

/// Speak a short preview utterance immediately using the native local TTS engine (Win32 SAPI COM / espeak-ng).
pub async fn preview_speak(text: &str) -> Result<()> {
    preview_speak_on(text, None).await
}

/// Speak a short preview utterance immediately on a specific speaker output device (or system default when `None`).
pub async fn preview_speak_on(text: &str, speaker_device: Option<&str>) -> Result<()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let clipped: String = trimmed.chars().take(1000).collect();
    match timeout(Duration::from_secs(30), speak(&clipped, speaker_device)).await {
        Ok(res) => res,
        Err(_) => {
            stop_speaking();
            anyhow::bail!("语音试听播报超时")
        }
    }
}

#[derive(Default)]
struct Labels(Option<(String, Instant)>);

impl Labels {
    fn accept(&mut self, text: &str, now: Instant) -> bool {
        let normalized = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if normalized.is_empty() {
            return false;
        }
        let redraw = self.0.as_ref().is_some_and(|(last, t)| {
            last == &normalized && now.duration_since(*t) < Duration::from_secs(4)
        });
        self.0 = Some((normalized, now));
        !redraw
    }
}

pub struct Readback {
    labels: Labels,
    latest: watch::Sender<Option<(u64, String)>>,
    seq: u64,
    job: JoinHandle<()>,
}

impl Readback {
    pub fn start(speaker_device: Option<String>) -> Self {
        let (latest, mut rx) = watch::channel::<Option<(u64, String)>>(None);
        let job = tokio::spawn(async move {
            loop {
                if rx.changed().await.is_err() {
                    break;
                }
                loop {
                    let next = rx.borrow_and_update().clone();
                    let Some((_, text)) = next else {
                        break;
                    };
                    println!("[LOCAL SPEECH] Reading ink label");
                    let speaker = speaker_device.as_deref();
                    tokio::select! {
                        biased;
                        changed = rx.changed() => {
                            // A newer label arrived (or channel closed): preempt current speech immediately.
                            stop_speaking();
                            if changed.is_err() {
                                return;
                            }
                            continue;
                        }
                        outcome = timeout(Duration::from_secs(30), speak(&text, speaker)) => {
                            match outcome {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => eprintln!("[LOCAL SPEECH] {e:#}"),
                                Err(_) => {
                                    stop_speaking();
                                    eprintln!("[LOCAL SPEECH] Playback timeout");
                                }
                            }
                            break;
                        }
                    }
                }
            }
        });
        Self {
            labels: Labels::default(),
            latest,
            seq: 0,
            job,
        }
    }

    pub fn add(&mut self, text: &str) {
        if self.labels.accept(text, Instant::now()) {
            self.seq = self.seq.wrapping_add(1);
            let clipped: String = text.chars().take(1000).collect();
            let _ = self.latest.send(Some((self.seq, clipped)));
        }
    }
}

impl Drop for Readback {
    fn drop(&mut self) {
        self.job.abort();
        stop_speaking();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redraws_extend_the_deduplication_window() {
        let mut labels = Labels::default();
        let start = Instant::now();
        let accepted: Vec<_> = [
            (0, "Farewell"),
            (1, "  farewell "),
            (3, "FAREWELL"),
            (8, "Farewell"),
            (9, "Done"),
        ]
        .into_iter()
        .filter(|(t, s)| labels.accept(s, start + Duration::from_secs(*t)))
        .map(|(_, s)| s)
        .collect();
        assert_eq!(accepted, ["Farewell", "Farewell", "Done"]);
    }

    #[tokio::test]
    async fn preview_speak_empty_text_is_noop() {
        preview_speak("   ").await.unwrap();
        preview_speak_on("  ", Some("Default Speaker")).await.unwrap();
        assert!(!is_speaking());
    }

    #[test]
    fn stop_speaking_leaves_speaking_flag_false() {
        stop_speaking();
        assert!(!is_speaking());
    }
}
