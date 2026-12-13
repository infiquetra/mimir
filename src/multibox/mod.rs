//! Full-window pilot previews and one-client switching.
#[cfg(target_os = "macos")]
mod capture;
pub mod dock_strip;
#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
mod panel;
pub mod sck_metal;
pub mod switcher;

use crate::daemon::hotkey::{HotkeyAction, HotkeyChord};
use dock_strip::DockStrip;
#[cfg(target_os = "macos")]
pub(crate) use native::Deck;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub pid: u32,
    pub window_id: u32,
    pub title: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TccStatus {
    Granted,
    ScreenRecordingDenied,
    AccessibilityDenied,
    #[default]
    Unavailable,
    Demo,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Bindings {
    cycle: bool,
    pilots: Vec<(HotkeyChord, u32, String)>,
}

impl Bindings {
    pub(crate) fn for_dock(dock: &DockStrip, demo: bool) -> Self {
        if demo || !dock.visible || dock.status != TccStatus::Granted {
            return Self::default();
        }
        let mut bindings = Self::default();
        for pilot in dock.pilots() {
            if pilot.pid == 0 {
                continue;
            }
            let prefs = dock.pilot_settings(&pilot.name);
            if !prefs.enabled {
                continue;
            }
            bindings.cycle = dock.cycle_hotkeys;
            if let Some(chord) = prefs
                .hotkey
                .and_then(|f| f.checked_sub(13))
                .and_then(HotkeyChord::pilot)
            {
                bindings.pilots.push((chord, pilot.pid, pilot.name.clone()));
            }
        }
        bindings
    }

    pub(crate) fn actions(&self) -> impl Iterator<Item = (HotkeyChord, HotkeyAction)> + '_ {
        self.pilots
            .iter()
            .map(|(chord, pid, _)| (*chord, HotkeyAction::ActivateClients(vec![*pid])))
            .chain(
                [false, true]
                    .into_iter()
                    .filter(|_| self.cycle)
                    .map(|previous| {
                        (
                            HotkeyChord::cycle(previous),
                            HotkeyAction::CycleClient { previous },
                        )
                    }),
            )
    }
}

pub(crate) fn activate(dock: &DockStrip, pid: u32) {
    if !dock.visible || dock.status != TccStatus::Granted || crate::app::tray::runtime_headless() {
        return;
    }
    #[cfg(target_os = "macos")]
    if capture::preflight() != TccStatus::Granted {
        return;
    }
    if let Some(tile) = dock
        .pilots()
        .iter()
        .find(|p| p.pid == pid && dock.pilot_settings(&p.name).enabled)
    {
        switcher::activate(pid, &tile.name);
    }
}

pub(crate) fn cycle(dock: &DockStrip, previous: bool) {
    #[cfg(target_os = "macos")]
    if dock.cycle_hotkeys
        && dock.visible
        && dock.status == TccStatus::Granted
        && !crate::app::tray::runtime_headless()
    {
        let live: Vec<_> = dock
            .pilots()
            .iter()
            .filter(|p| dock.pilot_settings(&p.name).enabled && native::running(p.pid))
            .map(|p| p.pid)
            .collect();
        if let Some(pid) = switcher::cycle(&live, native::active_pid(), previous) {
            activate(dock, pid);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (dock, previous);
}
