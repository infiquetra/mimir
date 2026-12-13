//! One-to-one global hotkeys. No input is forwarded to other applications.

use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HotkeyKey {
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    Space,
    C,
    H,
    M,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct HotkeyModifiers {
    pub command: bool,
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct HotkeyChord {
    pub key: HotkeyKey,
    pub modifiers: HotkeyModifiers,
}

impl HotkeyChord {
    pub fn panic_mute() -> Self {
        Self {
            key: HotkeyKey::M,
            modifiers: HotkeyModifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
        }
    }

    pub fn hud_layout() -> Self {
        Self {
            key: HotkeyKey::H,
            modifiers: HotkeyModifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
        }
    }

    pub fn clipboard_triage() -> Self {
        Self {
            key: HotkeyKey::C,
            modifiers: HotkeyModifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
        }
    }
    pub fn clipboard_triage_alternate() -> Self {
        Self {
            key: HotkeyKey::C,
            modifiers: HotkeyModifiers {
                command: true,
                alt: true,
                ..Default::default()
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HotkeyAction {
    ClipboardTriage,
    ToggleHudLayout,
    PanicMute,
    ActivateClients(Vec<u32>),
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum HotkeyBindError {
    #[error("hotkey violates the binding policy")]
    PolicyViolation,
    #[error("global hotkey unavailable: {0}")]
    Backend(String),
}

pub trait GlobalHotkeyBackend {
    fn register(&mut self, chord: HotkeyChord) -> Result<(), HotkeyBindError>;
    fn poll_pressed(&mut self) -> Vec<HotkeyChord>;
}

pub struct NoOpHotkeyBackend;
impl GlobalHotkeyBackend for NoOpHotkeyBackend {
    fn register(&mut self, _chord: HotkeyChord) -> Result<(), HotkeyBindError> {
        Ok(())
    }
    fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
        Vec::new()
    }
}

pub struct HotkeyRegistry {
    backend: Box<dyn GlobalHotkeyBackend>,
    bindings: HashMap<HotkeyChord, HotkeyAction>,
}

impl HotkeyRegistry {
    pub fn new(backend: Box<dyn GlobalHotkeyBackend>) -> Self {
        Self {
            backend,
            bindings: HashMap::new(),
        }
    }

    pub fn bind(
        &mut self,
        chord: HotkeyChord,
        action: HotkeyAction,
    ) -> Result<(), HotkeyBindError> {
        let bare = chord.modifiers == HotkeyModifiers::default();
        let reserved_function = matches!(
            chord.key,
            HotkeyKey::F1
                | HotkeyKey::F2
                | HotkeyKey::F3
                | HotkeyKey::F4
                | HotkeyKey::F5
                | HotkeyKey::F6
                | HotkeyKey::F7
                | HotkeyKey::F8
        );
        let reserved_space = chord.key == HotkeyKey::Space
            && chord.modifiers.command
            && !chord.modifiers.control
            && !chord.modifiers.alt
            && !chord.modifiers.shift;
        if self.bindings.contains_key(&chord)
            || self.bindings.values().any(|existing| existing == &action)
            || (bare && reserved_function)
            || reserved_space
            || matches!(&action, HotkeyAction::ActivateClients(pids) if pids.len() != 1 || pids[0] == 0)
        {
            tracing::debug!("[DAEMON] rejected global hotkey binding by policy");
            return Err(HotkeyBindError::PolicyViolation);
        }
        self.backend.register(chord)?;
        self.bindings.insert(chord, action);
        tracing::debug!("[DAEMON] registered global hotkey binding");
        Ok(())
    }

    pub fn poll_pressed(&mut self) -> Vec<HotkeyAction> {
        self.backend
            .poll_pressed()
            .into_iter()
            .filter_map(|chord| self.bindings.get(&chord).cloned())
            .collect()
    }
}

/// Construct on the main thread, where the macOS event loop runs.
pub fn platform_backend(demo: bool) -> Result<Box<dyn GlobalHotkeyBackend>, HotkeyBindError> {
    #[cfg(all(target_os = "macos", not(test)))]
    if !demo {
        return Ok(Box::new(native::NativeHotkeyBackend::new()?));
    }
    let _ = demo;
    Ok(Box::new(NoOpHotkeyBackend))
}

#[cfg(all(target_os = "macos", not(test)))]
mod native {
    use super::*;
    use global_hotkey::{
        hotkey::{Code, HotKey, Modifiers},
        GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    static ACTIVE: AtomicBool = AtomicBool::new(false);

    pub struct NativeHotkeyBackend {
        manager: GlobalHotKeyManager,
        registered: HashMap<u32, (HotKey, HotkeyChord)>,
    }
    impl NativeHotkeyBackend {
        pub fn new() -> Result<Self, HotkeyBindError> {
            if ACTIVE
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err(HotkeyBindError::Backend(
                    "global hotkey event queue already owned".into(),
                ));
            }
            match GlobalHotKeyManager::new() {
                Ok(manager) => {
                    while GlobalHotKeyEvent::receiver().try_recv().is_ok() {}
                    Ok(Self {
                        manager,
                        registered: HashMap::new(),
                    })
                }
                Err(error) => {
                    ACTIVE.store(false, Ordering::Release);
                    Err(HotkeyBindError::Backend(error.to_string()))
                }
            }
        }
    }
    impl GlobalHotkeyBackend for NativeHotkeyBackend {
        fn register(&mut self, chord: HotkeyChord) -> Result<(), HotkeyBindError> {
            let mut modifiers = Modifiers::empty();
            if chord.modifiers.command {
                modifiers |= Modifiers::META;
            }
            if chord.modifiers.control {
                modifiers |= Modifiers::CONTROL;
            }
            if chord.modifiers.alt {
                modifiers |= Modifiers::ALT;
            }
            if chord.modifiers.shift {
                modifiers |= Modifiers::SHIFT;
            }
            let key = match chord.key {
                HotkeyKey::F1 => Code::F1,
                HotkeyKey::F2 => Code::F2,
                HotkeyKey::F3 => Code::F3,
                HotkeyKey::F4 => Code::F4,
                HotkeyKey::F5 => Code::F5,
                HotkeyKey::F6 => Code::F6,
                HotkeyKey::F7 => Code::F7,
                HotkeyKey::F8 => Code::F8,
                HotkeyKey::Space => Code::Space,
                HotkeyKey::C => Code::KeyC,
                HotkeyKey::H => Code::KeyH,
                HotkeyKey::M => Code::KeyM,
            };
            let hotkey = HotKey::new(Some(modifiers), key);
            self.manager
                .register(hotkey)
                .map_err(|e| HotkeyBindError::Backend(e.to_string()))?;
            self.registered.insert(hotkey.id(), (hotkey, chord));
            Ok(())
        }
        fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
            let mut pressed = Vec::new();
            while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
                if event.state == HotKeyState::Pressed {
                    if let Some((_, chord)) = self.registered.get(&event.id) {
                        pressed.push(*chord);
                    }
                }
            }
            pressed
        }
    }
    impl Drop for NativeHotkeyBackend {
        fn drop(&mut self) {
            for (hotkey, _) in self.registered.values() {
                if let Err(error) = self.manager.unregister(*hotkey) {
                    tracing::debug!("[DAEMON] failed to unregister global hotkey: {error}");
                }
            }
            ACTIVE.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_pill_layout_uses_one_distinct_binding_alongside_clipboard() {
        let mut registry = HotkeyRegistry::new(Box::new(NoOpHotkeyBackend));
        let chord = HotkeyChord::hud_layout();
        assert_ne!(chord, HotkeyChord::clipboard_triage_alternate());
        registry
            .bind(
                HotkeyChord::clipboard_triage(),
                HotkeyAction::ClipboardTriage,
            )
            .unwrap();
        registry.bind(chord, HotkeyAction::ToggleHudLayout).unwrap();
        assert_eq!(
            registry.bind(chord, HotkeyAction::ActivateClients(vec![1])),
            Err(HotkeyBindError::PolicyViolation)
        );
    }

    #[test]
    fn shopping_interchange_hotkey_policy_rejects_reserved_and_duplicate_bindings() {
        let mut registry = HotkeyRegistry::new(Box::new(NoOpHotkeyBackend));
        let chord = HotkeyChord::clipboard_triage();
        assert_eq!(
            registry.bind(chord, HotkeyAction::ActivateClients(vec![0])),
            Err(HotkeyBindError::PolicyViolation)
        );
        assert!(registry.bind(chord, HotkeyAction::ClipboardTriage).is_ok());
        assert_eq!(
            registry.bind(chord, HotkeyAction::ClipboardTriage),
            Err(HotkeyBindError::PolicyViolation)
        );
        let mut registry = HotkeyRegistry::new(Box::new(NoOpHotkeyBackend));
        for key in [
            HotkeyKey::F1,
            HotkeyKey::F2,
            HotkeyKey::F3,
            HotkeyKey::F4,
            HotkeyKey::F5,
            HotkeyKey::F6,
            HotkeyKey::F7,
            HotkeyKey::F8,
        ] {
            assert_eq!(
                registry.bind(
                    HotkeyChord {
                        key,
                        modifiers: HotkeyModifiers::default()
                    },
                    HotkeyAction::ClipboardTriage
                ),
                Err(HotkeyBindError::PolicyViolation)
            );
        }
        assert_eq!(
            registry.bind(
                HotkeyChord {
                    key: HotkeyKey::Space,
                    modifiers: HotkeyModifiers {
                        command: true,
                        ..Default::default()
                    }
                },
                HotkeyAction::ClipboardTriage
            ),
            Err(HotkeyBindError::PolicyViolation)
        );
        assert_eq!(
            registry.bind(
                HotkeyChord {
                    key: HotkeyKey::F1,
                    modifiers: HotkeyModifiers {
                        control: true,
                        ..Default::default()
                    }
                },
                HotkeyAction::ActivateClients(vec![1, 2])
            ),
            Err(HotkeyBindError::PolicyViolation)
        );
    }

    #[test]
    fn shopping_interchange_routes_only_registered_actions() {
        struct Events(Vec<HotkeyChord>);
        impl GlobalHotkeyBackend for Events {
            fn register(&mut self, _: HotkeyChord) -> Result<(), HotkeyBindError> {
                Ok(())
            }
            fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
                std::mem::take(&mut self.0)
            }
        }
        let chord = HotkeyChord::clipboard_triage();
        let other = HotkeyChord::clipboard_triage_alternate();
        let mut registry = HotkeyRegistry::new(Box::new(Events(vec![other, chord])));
        registry.bind(chord, HotkeyAction::ClipboardTriage).unwrap();
        assert_eq!(registry.poll_pressed(), vec![HotkeyAction::ClipboardTriage]);
        assert!(registry.poll_pressed().is_empty());
        assert_eq!(
            registry.bind(other, HotkeyAction::ClipboardTriage),
            Err(HotkeyBindError::PolicyViolation)
        );
    }

    #[test]
    fn shopping_interchange_failed_registration_does_not_reserve_a_chord() {
        struct Failing;
        impl GlobalHotkeyBackend for Failing {
            fn register(&mut self, _: HotkeyChord) -> Result<(), HotkeyBindError> {
                Err(HotkeyBindError::Backend("unavailable".into()))
            }
            fn poll_pressed(&mut self) -> Vec<HotkeyChord> {
                Vec::new()
            }
        }
        let mut registry = HotkeyRegistry::new(Box::new(Failing));
        let chord = HotkeyChord::clipboard_triage();
        for _ in 0..2 {
            assert!(matches!(
                registry.bind(chord, HotkeyAction::ClipboardTriage),
                Err(HotkeyBindError::Backend(_))
            ));
        }
    }
}
