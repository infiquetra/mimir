//! A single serial worker owns both sound engines. Dropping its handle
//! cancels the session independently of the bounded sound command queue.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::{autoreleasepool, Retained};
use objc2_avf_audio::{AVSpeechBoundary, AVSpeechSynthesizer, AVSpeechUtterance};
use objc2_foundation::NSString;
use tokio::sync::{mpsc, oneshot};

use super::earcons::{KiraBackend, OutputDevice};
use super::spotter::{Output, Speech, CAPACITY};
use super::tts::{speech_or_fallback, SpeechSynthesizer, VoiceForgeClient};
use super::AudioSettings;

struct NativeSpeech(Retained<AVSpeechSynthesizer>);

impl NativeSpeech {
    fn new() -> Self {
        // SAFETY: Owned for the lifetime of this worker and never sent across
        // threads. No delegates, voice downloads or user-provided voice objects.
        Self(autoreleasepool(|_| unsafe { AVSpeechSynthesizer::new() }))
    }
}

impl SpeechSynthesizer for NativeSpeech {
    fn speak(&mut self, text: &str, gain: f32) {
        // SAFETY: A fresh retained utterance is configured once before
        // submission. NSString copies the closed-vocabulary phrase. AVFAudio
        // owns the submitted speech and volume is normalized to its [0,1] range.
        autoreleasepool(|_| unsafe {
            let line = AVSpeechUtterance::speechUtteranceWithString(&NSString::from_str(text));
            line.setVolume(gain);
            self.0.speakUtterance(&line);
        });
    }

    fn stop(&mut self) {
        // SAFETY: Same worker and retained instance, using a valid boundary.
        unsafe { self.0.stopSpeakingAtBoundary(AVSpeechBoundary::Immediate) };
    }

    fn busy(&self) -> bool {
        // SAFETY: The property is queried on the owning thread.
        unsafe { self.0.isSpeaking() }
    }
}

struct Command {
    output: Output,
    gain: f32,
    forge: Option<(String, String)>,
}

#[derive(Debug)]
pub struct Worker {
    // The receiver wakes on sender drop, even when the command channel is full.
    _cancel: oneshot::Sender<()>,
    tx: mpsc::Sender<Command>,
    degraded: Arc<AtomicBool>,
}

impl Worker {
    pub(super) fn start() -> Option<Self> {
        let (tx, rx) = mpsc::channel(CAPACITY);
        let (cancel, shutdown) = oneshot::channel();
        let degraded = Arc::new(AtomicBool::new(false));
        let status = Arc::clone(&degraded);
        std::thread::Builder::new()
            .name("vardis-audio".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let Some(mut mixer) = KiraBackend::start() else {
                    return;
                };
                let mut speech = NativeSpeech::new();
                runtime.block_on(session(&mut mixer, &mut speech, rx, shutdown, &status));
            })
            .ok()?;
        Some(Self {
            _cancel: cancel,
            tx,
            degraded,
        })
    }

    pub(super) fn enqueue(&self, output: Output, gain: f32, settings: &AudioSettings) {
        let forge = (settings.voice_forge && matches!(output, Output::Speech(_)))
            .then(|| (settings.endpoint.clone(), settings.voice_id.clone()));
        if self
            .tx
            .try_send(Command {
                output,
                gain,
                forge,
            })
            .is_err()
        {
            tracing::debug!("[DAEMON] dropped tactical cue, mixer unavailable or busy");
        }
    }

    pub(super) fn failed(&self) -> bool {
        self.tx.is_closed()
    }

    pub(super) fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }
}

async fn session(
    mixer: &mut KiraBackend<impl OutputDevice>,
    speech: &mut impl SpeechSynthesizer,
    rx: mpsc::Receiver<Command>,
    shutdown: oneshot::Receiver<()>,
    status: &AtomicBool,
) {
    tokio::select! {
        biased;
        _ = shutdown => {}
        _ = play(mixer, speech, rx, status) => {}
    }
    mixer.stop();
    speech.stop();
}

async fn play(
    mixer: &mut KiraBackend<impl OutputDevice>,
    speech: &mut impl SpeechSynthesizer,
    mut rx: mpsc::Receiver<Command>,
    degraded: &AtomicBool,
) {
    let mut waiting = VecDeque::new();
    // At most one synthesis request is in progress. The worker can still
    // handle immediate earcons, stop or session teardown during network I/O.
    let mut requests = tokio::task::JoinSet::<(Speech, f32, Option<Vec<i16>>)>::new();
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(Command { output, gain, forge }) = msg else { return };
                if rx.is_closed() { return; }
                match output {
                    Output::Earcon(cue) => if !mixer.earcon(cue, gain) { return },
                    Output::Speech(line) => if waiting.len() < CAPACITY {
                        waiting.push_back((line, gain, forge));
                    },
                }
            }
            result = requests.join_next(), if !requests.is_empty() => {
                let Some(Ok((line, gain, samples))) = result else { return };
                if rx.is_closed() { return; }
                degraded.store(samples.is_none(), Ordering::Relaxed);
                if line.fresh(Instant::now()) {
                    if let Some(samples) = speech_or_fallback(samples, speech, &line.text, gain) {
                        if !mixer.voice(samples, gain) { return; }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(if waiting.is_empty() { 500 } else { 20 })) => {}
        }
        if !mixer.healthy() || rx.is_closed() {
            return;
        }
        if !waiting.is_empty() && requests.is_empty() && !mixer.voice_busy() && !speech.busy() {
            while let Some((line, gain, forge)) = waiting.pop_front() {
                if !line.fresh(Instant::now()) {
                    continue;
                }
                if let Some((endpoint, voice)) = forge {
                    requests.spawn(async move {
                        let samples =
                            VoiceForgeClient::synthesize(&endpoint, &voice, &line.text).await;
                        (line, gain, samples)
                    });
                } else {
                    speech.speak(&line.text, gain);
                }
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{earcons::Cue, spotter::Queue, AudioBackend, AudioSpotter};
    use tokio::io::AsyncReadExt;

    #[derive(Default)]
    struct Recorder {
        spoken: usize,
        stopped: bool,
    }

    impl SpeechSynthesizer for Recorder {
        fn speak(&mut self, _: &str, _: f32) {
            self.spoken += 1;
        }
        fn stop(&mut self) {
            self.stopped = true;
        }
        fn busy(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn audio_spotter_mute_cancels_live_request_without_late_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, rx) = mpsc::channel(CAPACITY);
        let (cancel, shutdown) = oneshot::channel();
        let degraded = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            tx,
            _cancel: cancel,
            degraded: Arc::clone(&degraded),
        };
        let mut mixer = KiraBackend::mock();
        let mut speech = Recorder::default();
        let mut audio = AudioSpotter::default();
        audio.settings.voice_forge = true;
        audio.settings.endpoint = format!("http://{}", listener.local_addr().unwrap());
        let now = Instant::now();
        let mut queue = Queue::default();
        queue.signal(Cue::HoldFull, now, 5);
        queue.signal(Cue::CriticalMass, now, 5);
        for output in queue.drain(now) {
            worker.enqueue(output, 0.5, &audio.settings);
        }
        audio.backend = AudioBackend::MacOs(worker);
        let mute = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 32];
            socket.read_exact(&mut request).await.unwrap();
            audio.panic_mute();
            let mut rest = Vec::new();
            socket.read_to_end(&mut rest).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(
                session(&mut mixer, &mut speech, rx, shutdown, &degraded),
                mute
            );
        })
        .await
        .unwrap();
        assert!(speech.stopped);
        assert_eq!(speech.spoken, 0);
        assert!(!degraded.load(Ordering::Relaxed));
        assert!(matches!(audio.backend, AudioBackend::NoOp));
    }
}
