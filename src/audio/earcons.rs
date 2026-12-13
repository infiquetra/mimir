//! Tactical sounds, synthesized on the audio worker and played from memory.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cue {
    HostileHere,
    HostileAdjacent,
    HostileNearby,
    CriticalMass,
    DamageSpike,
    HoldFull,
}

#[cfg(any(target_os = "macos", test))]
const SAMPLE_RATE: usize = 24_000;

#[cfg(any(target_os = "macos", test))]
fn waveform(cue: Cue) -> impl Iterator<Item = [f32; 2]> {
    // Closer hostiles pulse faster and higher. Keep both channels audible
    // even on a single earbud, with the closest threat centered.
    let (notes, note_ms, [left, right]): (&[f32], usize, [f32; 2]) = match cue {
        Cue::HostileHere => (&[988.0, 988.0, 988.0], 64, [0.75, 0.75]),
        Cue::HostileAdjacent => (&[740.0, 740.0], 92, [1.0, 0.4]),
        Cue::HostileNearby => (&[494.0], 156, [0.4, 1.0]),
        Cue::CriticalMass => (&[392.0, 247.0], 160, [1.0, 0.4]),
        Cue::DamageSpike => (&[1175.0, 587.0, 1175.0, 587.0], 48, [0.4, 1.0]),
        Cue::HoldFull => (&[523.0, 659.0, 784.0], 100, [0.75, 0.75]),
    };
    const MS: usize = SAMPLE_RATE / 1000;
    let length = note_ms * MS;
    let period = length + 24 * MS;
    (0..period * notes.len() - 24 * MS).map(move |i| {
        let offset = i % period;
        if offset >= length {
            return [0.0; 2];
        }
        // Taper both ends of each note to avoid clicks at phase resets.
        let attack = offset as f32 / (5 * MS) as f32;
        let release = (length - 1 - offset) as f32 / (36 * MS) as f32;
        let phase = std::f32::consts::TAU * notes[i / period] * offset as f32 / SAMPLE_RATE as f32;
        let sample = 0.3 * attack.min(release).min(1.0) * phase.sin();
        [left * sample, right * sample]
    })
}

#[cfg(target_os = "macos")]
pub(crate) use playback::{KiraBackend, OutputDevice};

#[cfg(target_os = "macos")]
mod playback {
    use super::*;
    use kira::{
        backend::Backend,
        sound::{
            static_sound::{StaticSoundData, StaticSoundHandle},
            PlaybackState,
        },
        AudioManager, DefaultBackend, Frame, Tween,
    };

    fn sound(frames: impl Iterator<Item = Frame>, gain: f32) -> StaticSoundData {
        // Apply linear gain to samples. Kira's volume setter takes decibels.
        StaticSoundData {
            sample_rate: SAMPLE_RATE as u32,
            frames: frames.map(|frame| frame * gain).collect(),
            settings: Default::default(),
            slice: None,
        }
    }

    fn hard_stop(handle: &mut StaticSoundHandle) {
        handle.stop(Tween {
            duration: std::time::Duration::ZERO,
            ..Default::default()
        });
    }

    pub(crate) struct KiraBackend<B: Backend = DefaultBackend> {
        manager: AudioManager<B>,
        earcons: Vec<StaticSoundHandle>,
        voice: Option<StaticSoundHandle>,
    }

    pub(crate) trait OutputDevice: Backend {
        fn available(&mut self) -> bool;
    }

    impl OutputDevice for DefaultBackend {
        fn available(&mut self) -> bool {
            self.pop_error().is_none()
        }
    }

    #[cfg(test)]
    impl OutputDevice for kira::backend::mock::MockBackend {
        fn available(&mut self) -> bool {
            true
        }
    }

    impl KiraBackend {
        pub(crate) fn start() -> Option<Self> {
            if cfg!(test) {
                return None;
            }
            let manager = AudioManager::new(Default::default()).ok()?;
            tracing::debug!("[DAEMON] tactical audio mixer started");
            Some(Self::new(manager))
        }
    }

    impl<B: OutputDevice> KiraBackend<B> {
        pub(crate) fn healthy(&mut self) -> bool {
            self.manager.backend_mut().available()
        }

        fn new(manager: AudioManager<B>) -> Self {
            Self {
                manager,
                earcons: Vec::new(),
                voice: None,
            }
        }

        pub(crate) fn earcon(&mut self, cue: Cue, gain: f32) -> bool {
            self.earcons.retain(|h| h.state() != PlaybackState::Stopped);
            if gain == 0.0 {
                return true;
            }
            let frames = waveform(cue).map(|[l, r]| Frame::new(l, r));
            let Ok(handle) = self.manager.play(sound(frames, gain)) else {
                return false;
            };
            self.earcons.push(handle);
            true
        }

        pub(crate) fn voice(&mut self, pcm: Vec<i16>, gain: f32) -> bool {
            if gain == 0.0 || pcm.is_empty() {
                return true;
            }
            let frames = pcm
                .into_iter()
                .map(|s| Frame::from_mono(f32::from(s) / 32768.0));
            let Ok(handle) = self.manager.play(sound(frames, gain)) else {
                return false;
            };
            if let Some(mut previous) = self.voice.replace(handle) {
                hard_stop(&mut previous);
            }
            true
        }

        pub(crate) fn voice_busy(&self) -> bool {
            self.voice
                .as_ref()
                .is_some_and(|v| v.state() != PlaybackState::Stopped)
        }

        pub(crate) fn stop(&mut self) {
            for handle in &mut self.earcons {
                hard_stop(handle);
            }
            self.earcons.clear();
            if let Some(mut voice) = self.voice.take() {
                hard_stop(&mut voice);
            }
        }
    }

    #[cfg(test)]
    impl KiraBackend<kira::backend::mock::MockBackend> {
        pub(crate) fn mock() -> Self {
            let mut manager =
                AudioManager::<kira::backend::mock::MockBackend>::new(Default::default()).unwrap();
            manager.backend_mut().set_sample_rate(SAMPLE_RATE as u32);
            Self::new(manager)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn audio_spotter_linear_gain_and_silent_channels() {
            let frame = Frame::new(-1.0, 0.5);
            let data = sound(std::iter::once(frame), 0.5);
            assert_eq!(data.frames[0], Frame::new(-0.5, 0.25));
            assert_eq!(data.sample_rate, 24_000);

            let mut backend = KiraBackend::mock();
            assert!(backend.earcon(Cue::HostileHere, 0.0));
            assert!(backend.voice(vec![i16::MAX], 0.0));
            assert!(!backend.voice_busy());
            assert_eq!(backend.manager.main_track().num_sounds(), 0);
        }

        #[test]
        fn audio_spotter_voice_busy_until_playback_completes() {
            let mut backend = KiraBackend::mock();
            assert!(backend.voice(vec![i16::MIN; 240], 1.0));
            assert!(backend.voice_busy());
            for _ in 0..3 {
                backend.manager.backend_mut().on_start_processing();
                backend.manager.backend_mut().process();
            }
            assert!(!backend.voice_busy());
        }

        #[test]
        fn audio_spotter_stops_playing_and_pending_sounds_without_a_fade() {
            let mut backend = KiraBackend::mock();
            assert!(backend.earcon(Cue::CriticalMass, 0.5));
            assert!(backend.voice(vec![400; SAMPLE_RATE], 0.5));
            backend.manager.backend_mut().on_start_processing();
            backend.manager.backend_mut().process();
            assert!(backend.voice_busy());
            assert!(backend.earcon(Cue::HostileHere, 0.5));
            assert_eq!(backend.manager.main_track().num_sounds(), 3);

            backend.stop();
            assert!(!backend.voice_busy());
            // The first block consumes the commands. The next removes stopped sounds.
            backend.manager.backend_mut().on_start_processing();
            backend.manager.backend_mut().process();
            backend.manager.backend_mut().on_start_processing();
            assert_eq!(backend.manager.main_track().num_sounds(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Cue::*;

    const CUES: [Cue; 6] = [
        HostileHere,
        HostileAdjacent,
        HostileNearby,
        CriticalMass,
        DamageSpike,
        HoldFull,
    ];

    #[test]
    fn audio_spotter_earcons_are_distinct_short_stereo_signals() {
        let sounds = CUES.map(|cue| waveform(cue).collect::<Vec<_>>());
        for (index, frames) in sounds.iter().enumerate() {
            assert!(frames.len() * 1000 < SAMPLE_RATE * 400);
            assert_eq!(frames.first(), Some(&[0.0; 2]));
            assert_eq!(frames.last(), Some(&[0.0; 2]));
            assert!(frames.iter().flatten().all(|sample| sample.abs() <= 1.0));
            assert!(frames.iter().any(|[l, r]| l.abs() > 0.05 && r.abs() > 0.05));
            for previous in &sounds[..index] {
                // Compare the overlapping samples so duration alone cannot distinguish cues.
                assert!(frames.iter().zip(previous).any(|(a, b)| a != b));
            }
        }
    }

    #[test]
    fn audio_spotter_hostiles_escalate_from_one_to_three_pulses() {
        for (cue, notes) in [(HostileNearby, 1), (HostileAdjacent, 2), (HostileHere, 3)] {
            let frames: Vec<_> = waveform(cue).collect();
            let mut active = false;
            let mut pulses = 0;
            for ms in frames.chunks(SAMPLE_RATE / 1000) {
                let audible = ms.iter().any(|[l, _]| l.abs() > 0.001);
                pulses += usize::from(audible && !active);
                active = audible;
            }
            assert_eq!(pulses, notes, "{cue:?}");
        }
    }

    #[test]
    fn audio_spotter_panning_keeps_both_channels_audible() {
        for cue in CUES {
            let (left, right) =
                waveform(cue).fold((0.0, 0.0), |(l, r), [x, y]| (l + x * x, r + y * y));
            assert!(left > 0.0 && right > 0.0);
            match cue {
                HostileHere | HoldFull => assert_eq!(left, right),
                HostileAdjacent | CriticalMass => assert!(left > 2.0 * right),
                HostileNearby | DamageSpike => assert!(right > 2.0 * left),
            }
        }
    }
}
