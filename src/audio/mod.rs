//! Tactical audio. Only derived cue kinds and short fixed phrases leave the model.

pub mod earcons;
#[cfg(target_os = "macos")]
mod native;
mod spotter;
#[cfg(test)]
mod tests;
pub mod tts;

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use spotter::{Output, Queue};

use crate::daemon::LogEvent;
use crate::starmap::{intel_fusion::IntelReport, UniverseGraph};

pub(crate) const SETTINGS_KEY: &str = "tactical_audio_v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub enabled: bool,
    pub muted: bool,
    pub master: f32,
    pub earcon: f32,
    pub voice: f32,
    pub cooldown_secs: u32,
    pub voice_forge: bool,
    pub endpoint: String,
    pub voice_id: String,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            muted: false,
            master: 0.7,
            earcon: 0.8,
            voice: 0.8,
            cooldown_secs: 5,
            voice_forge: false,
            endpoint: "http://127.0.0.1:9876/v1/audio/speech".into(),
            voice_id: "saga".into(),
        }
    }
}

impl AudioSettings {
    fn normalize(&mut self) {
        for gain in [&mut self.master, &mut self.earcon, &mut self.voice] {
            *gain = if gain.is_finite() {
                gain.clamp(0.0, 1.0)
            } else {
                0.0
            };
        }
        self.cooldown_secs = self.cooldown_secs.clamp(1, 60);
        if !tts::valid_endpoint(&self.endpoint) || !tts::valid_voice(&self.voice_id) {
            let defaults = Self::default();
            self.voice_forge = false;
            self.endpoint = defaults.endpoint;
            self.voice_id = defaults.voice_id;
            tracing::debug!("[DAEMON] rejected invalid local speech settings");
        }
    }

    pub(crate) fn restore(raw: Option<&str>) -> Self {
        let mut settings: Self = raw
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        settings.normalize();
        settings
    }

    pub(crate) fn active(&self) -> bool {
        self.enabled && !self.muted && self.master > 0.0 && (self.voice > 0.0 || self.earcon > 0.0)
    }

    fn gain(&self, output: &Output) -> f32 {
        self.master
            * match output {
                Output::Earcon(cue) => {
                    tracing::debug!(?cue, "[DAEMON] tactical cue ready");
                    self.earcon
                }
                Output::Speech(_) => self.voice,
            }
    }
}

#[derive(Debug, Default)]
pub enum AudioBackend {
    #[default]
    NoOp,
    #[cfg(target_os = "macos")]
    MacOs(native::Worker),
}

impl AudioBackend {
    fn start() -> Option<Self> {
        #[cfg(target_os = "macos")]
        if !headless() {
            return native::Worker::start().map(Self::MacOs);
        }
        None
    }
}

fn headless() -> bool {
    !cfg!(target_os = "macos")
        || crate::app::tray::runtime_headless()
        || std::env::var_os("VARDIS_DISABLE_TRAY").is_some()
        || std::env::var_os("ALIDADE_DISABLE_TRAY").is_some()
}

#[derive(Debug, Default)]
pub struct AudioSpotter {
    pub settings: AudioSettings,
    pub shortcut_unavailable: bool,
    pub degraded: bool,
    pub unavailable: bool,
    backend: AudioBackend,
    queue: Queue,
}

impl AudioSpotter {
    pub fn panic_mute(&mut self) {
        self.settings.muted = true;
        self.clear_pilot();
        tracing::debug!("[DAEMON] tactical audio muted");
    }

    pub fn toggle_mute(&mut self) {
        if self.settings.muted {
            self.settings.muted = false;
        } else {
            self.panic_mute();
        }
    }

    pub(crate) fn clear_pilot(&mut self) {
        // Dropping the sole worker handle cancels its entire session, including
        // any pending loopback request. New pilots never share a receiver.
        self.backend = AudioBackend::NoOp;
        self.queue = Queue::default();
        self.degraded = false;
    }

    pub(crate) fn game_event(&mut self, event: &LogEvent, now: Instant) {
        if self.settings.active() {
            if let Some(cue) = spotter::game_cue(event) {
                self.queue.signal(cue, now, self.settings.cooldown_secs);
            }
        }
    }

    pub(crate) fn intel(
        &mut self,
        graph: &UniverseGraph,
        origin: u32,
        report: &IntelReport,
        now: Instant,
    ) {
        if report.clear {
            self.queue.clear_system(report.system_id);
        } else if let Some(jumps) = spotter::distance(graph, origin, report.system_id) {
            self.queue.intel(
                report.system_id,
                jumps,
                report.hostile_count.unwrap_or(1),
                now,
            );
        }
    }

    fn device_failed(&mut self) {
        if !self.unavailable {
            tracing::warn!("[DAEMON] tactical audio output unavailable, continuing silently");
            self.unavailable = true;
        }
        self.clear_pilot();
    }

    fn ensure_output(&mut self, start: impl FnOnce() -> Option<AudioBackend>) {
        if !self.unavailable && matches!(self.backend, AudioBackend::NoOp) {
            match start() {
                Some(output) => self.backend = output,
                None => self.device_failed(),
            }
        }
        #[cfg(target_os = "macos")]
        if let AudioBackend::MacOs(worker) = &self.backend {
            if worker.failed() {
                self.device_failed();
            } else {
                self.degraded = self.settings.voice_forge && worker.degraded();
            }
        }
    }

    /// Called before painting, even when the dock is hidden. Never open an
    /// audio device, perform network I/O, or wait on a mixer from this thread.
    pub(crate) fn tick(&mut self, demo: bool, now: Instant) -> Option<Duration> {
        self.settings.normalize();
        if !self.settings.enabled {
            self.unavailable = false;
        }
        if demo || !self.settings.active() || self.unavailable || headless() {
            self.clear_pilot();
            return None;
        }
        self.ensure_output(AudioBackend::start);
        for output in self.queue.drain(now) {
            let gain = self.settings.gain(&output);
            if gain == 0.0 {
                continue;
            }
            match &self.backend {
                AudioBackend::NoOp => {}
                #[cfg(target_os = "macos")]
                AudioBackend::MacOs(worker) => worker.enqueue(output, gain, &self.settings),
            }
        }
        self.queue
            .deadline()
            .map(|due| due.saturating_duration_since(now))
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> bool {
        self.queue.has_pending()
    }
}
