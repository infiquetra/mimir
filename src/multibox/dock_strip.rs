//! Pilot discovery, capture preferences, and layout for the Magnetic Dock Strip.
//! Native windows, input registration, and capture are owned by the shell.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::app::viewports::{MonitorBounds, ViewportGeometry};
use crate::daemon::fsevents_logs::{LogEvent, LogEventKind, LogSource};
use crate::storage::repositories::CharacterRow;

use super::{TccStatus, WindowInfo};

pub const SETTINGS_KEY: &str = "multibox_dock_strip";
pub const FRAME_RATES: [u32; 3] = [5, 15, 30];
pub const THUMBNAIL_WIDTHS: [u32; 3] = [160, 240, 320];
pub const PILOT_HOTKEYS: std::ops::RangeInclusive<u8> = 13..=19;
const SETTINGS_VERSION: u32 = 1;
const COMBAT_DURATION: TimeDelta = TimeDelta::seconds(4);
const TACKLE_DURATION: TimeDelta = TimeDelta::seconds(8);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultiboxLayoutMode {
    #[default]
    MagneticDockStrip,
    FreeFloatingTiles,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PilotSettings {
    pub enabled: bool,
    pub hotkey: Option<u8>,
    pub layout: MultiboxLayoutMode,
    pub geometry: Option<ViewportGeometry>,
    display_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PilotTile {
    pub name: String,
    pub pid: u32,
    pub window_id: u32,
    pub character: Option<CharacterRow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PilotAlert {
    Combat,
    Tackle,
}

#[derive(Serialize, Deserialize)]
struct Settings {
    version: u32,
    visible: bool,
    fps: u32,
    width: u32,
    click_to_focus: bool,
    cycle_hotkeys: bool,
    dim_when_inactive: bool,
    dock_geometry: Option<ViewportGeometry>,
    pilots: BTreeMap<String, PilotSettings>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DockStrip {
    pub visible: bool,
    pub status: TccStatus,
    pub fps: u32,
    pub width: u32,
    pub click_to_focus: bool,
    pub cycle_hotkeys: bool,
    pub shortcuts_unavailable: bool,
    pub dim_when_inactive: bool,
    pub dock_geometry: Option<ViewportGeometry>,
    preferences: BTreeMap<String, PilotSettings>,
    pilots: Vec<PilotTile>,
    alerts: BTreeMap<String, (PilotAlert, DateTime<Utc>)>,
}

impl Default for DockStrip {
    fn default() -> Self {
        Self {
            visible: false,
            status: TccStatus::Unavailable,
            fps: 15,
            width: 240,
            click_to_focus: false,
            cycle_hotkeys: false,
            shortcuts_unavailable: false,
            dim_when_inactive: true,
            dock_geometry: None,
            preferences: BTreeMap::new(),
            pilots: Vec::new(),
            alerts: BTreeMap::new(),
        }
    }
}

impl DockStrip {
    #[cfg(target_os = "macos")]
    pub(super) fn receive_clients(&mut self, native: &Self) {
        self.status = native.status;
        if self.pilots != native.pilots {
            self.pilots.clone_from(&native.pilots);
        }
    }

    pub fn pilots(&self) -> &[PilotTile] {
        &self.pilots
    }

    /// Multiple appearances of a pilot or process resolve to one window.
    /// Sorting before deduplication keeps capture and switching stable when the
    /// WindowServer lists the same windows in a different order.
    pub fn update_windows(&mut self, windows: &[WindowInfo], linked: &[CharacterRow]) {
        let mut pilots = Vec::new();
        for window in windows {
            if window.pid == 0 || window.window_id == 0 {
                continue;
            }
            let Some(name) = window.title.strip_prefix("EVE - ").map(str::trim) else {
                continue;
            };
            if name.is_empty() || name.chars().any(char::is_control) {
                continue;
            }
            pilots.push(PilotTile {
                name: name.to_owned(),
                pid: window.pid,
                window_id: window.window_id,
                character: linked_pilot(linked, name),
            });
        }
        pilots.sort_by_cached_key(|pilot| {
            (
                pilot_key(&pilot.name),
                pilot.pid,
                pilot.window_id,
                pilot.name.clone(),
            )
        });
        let mut names = BTreeSet::new();
        let mut processes = BTreeSet::new();
        pilots.retain(|pilot| {
            let name = pilot_key(&pilot.name);
            if names.contains(&name) || processes.contains(&pilot.pid) {
                return false;
            }
            names.insert(name);
            processes.insert(pilot.pid);
            true
        });
        self.alerts.retain(|name, _| names.contains(name));
        if self.pilots != pilots {
            tracing::debug!(count = pilots.len(), "[UI] multibox windows changed");
            self.pilots = pilots;
        }
    }

    /// Permission loss invalidates all activation targets. Keep the last
    /// known pilot names and their local log borders; linked pilots can
    /// supply display names when discovery has never run.
    pub fn text_only(&mut self, linked: &[CharacterRow]) {
        if self.pilots.is_empty() {
            self.pilots = linked
                .iter()
                .map(|character| PilotTile {
                    name: character.name.clone(),
                    pid: 0,
                    window_id: 0,
                    character: Some(character.clone()),
                })
                .collect();
            self.pilots
                .sort_by_cached_key(|pilot| pilot_key(&pilot.name));
            self.pilots
                .dedup_by(|left, right| pilot_key(&left.name) == pilot_key(&right.name));
            return;
        }
        for pilot in &mut self.pilots {
            pilot.pid = 0;
            pilot.window_id = 0;
            pilot.character = linked_pilot(linked, &pilot.name);
        }
    }

    pub fn pilot_settings(&self, pilot: &str) -> PilotSettings {
        self.preferences
            .get(&pilot_key(pilot))
            .cloned()
            .unwrap_or_default()
    }

    /// The Settings view can edit a binding even after its client closes.
    pub fn configured_pilots(&self) -> impl Iterator<Item = &str> {
        self.preferences.iter().map(|(name, settings)| {
            if settings.display_name.is_empty() {
                name.as_str()
            } else {
                settings.display_name.as_str()
            }
        })
    }

    fn edit_pilot(&mut self, pilot: &str) -> &mut PilotSettings {
        let settings = self.preferences.entry(pilot_key(pilot)).or_default();
        if settings.display_name != pilot.trim() {
            settings.display_name = pilot.trim().into();
        }
        settings
    }

    pub fn set_pilot_enabled(&mut self, pilot: &str, enabled: bool) {
        self.edit_pilot(pilot).enabled = enabled;
        tracing::debug!(enabled, "[UI] multibox pilot capture preference changed");
    }

    pub fn hotkey_available(&self, pilot: &str, key: u8) -> bool {
        let owner = pilot_key(pilot);
        PILOT_HOTKEYS.contains(&key)
            && self
                .preferences
                .iter()
                .all(|(name, settings)| *name == owner || settings.hotkey != Some(key))
    }

    /// Assign only a supported key with no second target. Removing a binding
    /// works even while the window is closed or the pilot is disabled.
    pub fn set_hotkey(&mut self, pilot: &str, key: Option<u8>) -> bool {
        if key.is_some_and(|key| !self.hotkey_available(pilot, key)) {
            return false;
        }
        self.edit_pilot(pilot).hotkey = key;
        tracing::debug!(
            assigned = key.is_some(),
            "[UI] multibox pilot shortcut changed"
        );
        true
    }

    pub fn set_detached(&mut self, pilot: &str, detached: bool) {
        self.edit_pilot(pilot).layout = if detached {
            MultiboxLayoutMode::FreeFloatingTiles
        } else {
            MultiboxLayoutMode::MagneticDockStrip
        };
        tracing::debug!(detached, "[UI] multibox pilot layout changed");
    }

    pub fn observe_log(&mut self, event: &LogEvent, now: DateTime<Utc>) {
        if self.status == TccStatus::Demo
            || event.source != LogSource::GameLog
            || event.kind != LogEventKind::Combat
        {
            return;
        }
        let Some(listener) = event.listener.as_deref().map(pilot_key) else {
            return;
        };
        if !self
            .pilots
            .iter()
            .any(|pilot| pilot_key(&pilot.name) == listener)
        {
            return;
        }
        let body = event.body.to_ascii_lowercase();
        let alert = if ["warp scramble", "warp disrupt"]
            .iter()
            .any(|phrase| body.contains(phrase))
        {
            PilotAlert::Tackle
        } else {
            PilotAlert::Combat
        };
        if alert == PilotAlert::Combat && self.alert_for(&listener, now) == Some(PilotAlert::Tackle)
        {
            return;
        }
        self.alerts.insert(listener, (alert, now));
        tracing::debug!(?alert, "[DAEMON] multibox pilot combat border updated");
    }

    pub fn alert_for(&self, pilot: &str, now: DateTime<Utc>) -> Option<PilotAlert> {
        if self.alerts.is_empty() {
            return None;
        }
        let &(alert, received) = self.alerts.get(&pilot_key(pilot))?;
        let duration = match alert {
            PilotAlert::Combat => COMBAT_DURATION,
            PilotAlert::Tackle => TACKLE_DURATION,
        };
        let elapsed = now - received;
        (elapsed >= TimeDelta::zero() && elapsed < duration).then_some(alert)
    }

    pub fn clear_alerts(&mut self) {
        self.alerts.clear();
    }

    pub fn seed_demo(&mut self) {
        *self = Self::default();
        self.status = TccStatus::Demo;
        for name in ["Aster Vale", "Calder Nyx", "Mara Orin", "Sable Rook"] {
            self.pilots.push(PilotTile {
                name: name.into(),
                pid: 0,
                window_id: 0,
                character: None,
            });
            self.set_pilot_enabled(name, true);
        }
        tracing::debug!("[DEMO] multibox synthetic pilot tiles ready");
    }

    pub fn record_dock_geometry(&mut self, geometry: ViewportGeometry, demo: bool) {
        if (!demo || self.status == TccStatus::Demo) && valid_geometry(geometry) {
            self.dock_geometry = Some(geometry);
        }
    }

    pub fn record_pilot_geometry(&mut self, pilot: &str, geometry: ViewportGeometry, demo: bool) {
        if (!demo || self.status == TccStatus::Demo) && valid_geometry(geometry) {
            if let Some(settings) = self
                .preferences
                .get_mut(&pilot_key(pilot))
                .filter(|settings| settings.layout == MultiboxLayoutMode::FreeFloatingTiles)
            {
                settings.geometry = Some(geometry);
            }
        }
    }

    /// Live-only app_settings document. Process IDs, permission status and
    /// session alerts are intentionally absent from its schema.
    pub fn encode_settings(&self, demo: bool) -> Option<String> {
        if demo || self.status == TccStatus::Demo {
            return None;
        }
        serde_json::to_string(&Settings {
            version: SETTINGS_VERSION,
            visible: self.visible,
            fps: self.fps,
            width: self.width,
            click_to_focus: self.click_to_focus,
            cycle_hotkeys: self.cycle_hotkeys,
            dim_when_inactive: self.dim_when_inactive,
            dock_geometry: self
                .dock_geometry
                .filter(|geometry| valid_geometry(*geometry)),
            pilots: self.preferences.clone(),
        })
        .ok()
    }

    pub fn restore_settings(&mut self, json: &str, demo: bool) -> bool {
        if demo {
            return false;
        }
        let Ok(settings) = serde_json::from_str::<Settings>(json) else {
            tracing::debug!("[UI] ignored malformed multibox settings");
            return false;
        };
        if settings.version != SETTINGS_VERSION {
            tracing::debug!(
                version = settings.version,
                "[UI] ignored unknown multibox settings version"
            );
            return false;
        }
        self.visible = settings.visible;
        self.fps = if FRAME_RATES.contains(&settings.fps) {
            settings.fps
        } else {
            15
        };
        self.width = if THUMBNAIL_WIDTHS.contains(&settings.width) {
            settings.width
        } else {
            240
        };
        self.click_to_focus = settings.click_to_focus;
        self.cycle_hotkeys = settings.cycle_hotkeys;
        self.dim_when_inactive = settings.dim_when_inactive;
        self.dock_geometry = settings
            .dock_geometry
            .filter(|geometry| valid_geometry(*geometry));
        let mut assigned = BTreeSet::new();
        self.preferences.clear();
        for (name, mut pilot) in settings.pilots {
            let name = pilot_key(&name);
            if name.is_empty()
                || name.chars().any(char::is_control)
                || self.preferences.contains_key(&name)
            {
                continue;
            }
            pilot.hotkey = pilot
                .hotkey
                .filter(|key| PILOT_HOTKEYS.contains(key) && assigned.insert(*key));
            pilot.geometry = pilot.geometry.filter(|geometry| valid_geometry(*geometry));
            if pilot_key(&pilot.display_name) != name {
                pilot.display_name.clear();
            }
            self.preferences.insert(name, pilot);
        }
        true
    }
}

fn pilot_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn linked_pilot(linked: &[CharacterRow], name: &str) -> Option<CharacterRow> {
    let name = pilot_key(name);
    linked
        .iter()
        .find(|character| pilot_key(&character.name) == name)
        .cloned()
}

fn valid_geometry(geometry: ViewportGeometry) -> bool {
    geometry.x.is_finite()
        && geometry.y.is_finite()
        && geometry.width.is_finite()
        && geometry.height.is_finite()
        && geometry.width > 0.0
        && geometry.height > 0.0
}

/// Clamp the full frame into one usable monitor area. These panels can be
/// smaller than the workspace pop-outs, so that view's minimum size does
/// not apply here.
pub fn clamp_geometry(geometry: ViewportGeometry, monitor: MonitorBounds) -> ViewportGeometry {
    let monitor = if valid_geometry(ViewportGeometry::new(
        monitor.x,
        monitor.y,
        monitor.width,
        monitor.height,
    )) {
        monitor
    } else {
        MonitorBounds::FALLBACK_PRIMARY
    };
    let geometry = if valid_geometry(geometry) {
        geometry
    } else {
        ViewportGeometry::new(monitor.x, monitor.y, 240.0, 135.0)
    };
    let width = geometry.width.min(monitor.width);
    let height = geometry.height.min(monitor.height);
    ViewportGeometry::new(
        geometry
            .x
            .clamp(monitor.x, monitor.x + (monitor.width - width)),
        geometry
            .y
            .clamp(monitor.y, monitor.y + (monitor.height - height)),
        width,
        height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(pid: u32, window_id: u32, title: &str) -> WindowInfo {
        WindowInfo {
            pid,
            window_id,
            title: title.into(),
        }
    }

    fn linked(name: &str) -> CharacterRow {
        CharacterRow {
            name: name.into(),
            character_id: 99_000_001,
            ..Default::default()
        }
    }

    #[test]
    fn multibox_eula_preview_defaults_are_opt_in() {
        let dock = DockStrip::default();
        assert_eq!(dock.fps, 15);
        assert_eq!(dock.width, 240);
        assert!(!dock.visible);
        assert!(!dock.click_to_focus);
        assert!(!dock.cycle_hotkeys);
        assert!(dock.dim_when_inactive);
        let pilot = dock.pilot_settings("Aster Vale");
        assert!(!pilot.enabled);
        assert_eq!(pilot.hotkey, None);
        assert_eq!(pilot.layout, MultiboxLayoutMode::MagneticDockStrip);
    }

    #[test]
    fn multibox_eula_discovery_links_one_pilot_per_pid_in_stable_order() {
        let mut windows = vec![
            window(32, 500, "EVE - Sable Rook"),
            window(18, 201, "EVE - Aster Vale "),
            window(18, 200, "EVE - Aster Vale"),
            window(19, 210, "EVE - aster vale"),
            window(18, 250, "EVE - Mara Orin"),
            window(12, 100, "EVE - "),
            window(13, 101, "EVE Online Launcher"),
            window(0, 102, "EVE - Calder Nyx"),
        ];
        let profiles = [linked("aster vale")];
        let mut dock = DockStrip::default();
        dock.update_windows(&windows, &profiles);
        assert_eq!(
            dock.pilots()
                .iter()
                .map(|pilot| (pilot.name.as_str(), pilot.pid, pilot.window_id))
                .collect::<Vec<_>>(),
            [("Aster Vale", 18, 200), ("Sable Rook", 32, 500)],
        );
        assert_eq!(dock.pilots()[0].character.as_ref(), profiles.first());
        assert!(dock.pilots()[1].character.is_none());
        let previous = dock.pilots().to_vec();
        windows.reverse();
        dock.update_windows(&windows, &profiles);
        assert_eq!(dock.pilots(), previous);
        dock.update_windows(&windows[0..1], &profiles);
        assert!(dock.pilots().is_empty());
    }

    #[test]
    fn multibox_eula_hotkey_has_one_owner_after_duplicate_assignment_and_restore() {
        let mut dock = DockStrip::default();
        assert!(dock.set_hotkey("Aster Vale", Some(13)));
        assert!(!dock.set_hotkey("Mara Orin", Some(13)));
        assert!(!dock.set_hotkey("Mara Orin", Some(20)));
        assert!(dock.set_hotkey("Mara Orin", Some(14)));
        let saved = dock
            .encode_settings(false)
            .unwrap()
            .replace("\"hotkey\":14", "\"hotkey\":13");
        assert!(dock.restore_settings(&saved, false));
        assert_eq!(dock.pilot_settings("aster vale").hotkey, Some(13));
        assert_eq!(dock.pilot_settings("Mara Orin").hotkey, None);
        assert!(dock.set_hotkey("Aster Vale", None));
        assert!(dock.set_hotkey("Mara Orin", Some(13)));
    }

    #[test]
    fn multibox_eula_detach_round_trips_live_layout_and_clamps_on_restore() {
        let dock_rect = ViewportGeometry::new(112.0, 88.0, 800.0, 135.0);
        let tile_rect = ViewportGeometry::new(-3200.0, -60.0, 240.0, 135.0);
        let mut dock = DockStrip {
            visible: true,
            fps: 30,
            width: 320,
            click_to_focus: true,
            cycle_hotkeys: true,
            ..Default::default()
        };
        dock.record_dock_geometry(dock_rect, false);
        dock.set_pilot_enabled("Aster Vale", true);
        dock.set_detached("Aster Vale", true);
        dock.record_pilot_geometry("Aster Vale", tile_rect, false);
        let stored = dock.encode_settings(false).unwrap();
        let mut restored = DockStrip::default();
        assert!(restored.restore_settings(&stored, false));
        let prefs = restored.pilot_settings("Aster Vale");
        assert_eq!(prefs.layout, MultiboxLayoutMode::FreeFloatingTiles);
        assert!(
            prefs.enabled && restored.visible && restored.click_to_focus && restored.cycle_hotkeys
        );
        assert_eq!((restored.fps, restored.width), (30, 320));
        assert_eq!(restored.dock_geometry, Some(dock_rect));
        let bounds = MonitorBounds {
            x: 80.0,
            y: 28.0,
            width: 200.0,
            height: 100.0,
        };
        assert_eq!(
            clamp_geometry(prefs.geometry.unwrap(), bounds),
            ViewportGeometry::new(80.0, 28.0, 200.0, 100.0),
        );
        restored.set_detached("Aster Vale", false);
        let prefs = restored.pilot_settings("Aster Vale");
        assert_eq!(prefs.layout, MultiboxLayoutMode::MagneticDockStrip);
        assert_eq!(prefs.geometry, Some(tile_rect));
        let future = stored.replace("\"version\":1", "\"version\":99");
        assert!(!restored.restore_settings(&future, false));
        assert_eq!(
            restored.pilot_settings("Aster Vale").layout,
            MultiboxLayoutMode::MagneticDockStrip
        );
    }

    #[test]
    fn multibox_eula_demo_geometry_is_session_only() {
        let stored = DockStrip::default().encode_settings(false).unwrap();
        let mut demo = DockStrip::default();
        demo.seed_demo();
        assert_eq!(demo.status, TccStatus::Demo);
        assert_eq!(demo.pilots().len(), 4);
        assert!(demo
            .pilots()
            .iter()
            .all(|pilot| pilot.pid == 0 && pilot.window_id == 0));
        demo.set_detached("Aster Vale", true);
        let geometry = ViewportGeometry::new(42.0, 20.0, 240.0, 135.0);
        demo.record_pilot_geometry("Aster Vale", geometry, true);
        demo.record_dock_geometry(geometry, true);
        assert_eq!(demo.pilot_settings("Aster Vale").geometry, Some(geometry));
        assert_eq!(demo.dock_geometry, Some(geometry));
        assert_eq!(demo.encode_settings(true), None);
        assert_eq!(demo.encode_settings(false), None);
        assert!(!demo.restore_settings(&stored, true));
        assert_eq!(demo.dock_geometry, Some(geometry));
    }

    #[test]
    fn multibox_eula_combat_border_uses_only_matching_local_combat_logs() {
        let mut dock = DockStrip::default();
        dock.update_windows(
            &[
                window(11, 101, "EVE - Aster Vale"),
                window(12, 102, "EVE - Mara Orin"),
            ],
            &[],
        );
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut event = LogEvent {
            source: LogSource::ChatLog,
            kind: LogEventKind::Combat,
            timestamp: None,
            listener: Some("Aster Vale".into()),
            channel: None,
            speaker: None,
            body: "Warp scramble attempt from a hostile cruiser to you".into(),
        };
        dock.observe_log(&event, now);
        event.source = LogSource::GameLog;
        event.kind = LogEventKind::Notify;
        dock.observe_log(&event, now);
        assert_eq!(dock.alert_for("Aster Vale", now), None);
        event.kind = LogEventKind::Combat;
        event.listener = Some("Calder Nyx".into());
        dock.observe_log(&event, now);
        assert_eq!(dock.alert_for("Calder Nyx", now), None);
        event.listener = Some("aster vale".into());
        dock.observe_log(&event, now);
        assert_eq!(dock.alert_for("Aster Vale", now), Some(PilotAlert::Tackle));
        assert_eq!(dock.alert_for("Mara Orin", now), None);
        event.body = "35 from a hostile cruiser".into();
        dock.observe_log(&event, now);
        assert_eq!(dock.alert_for("Aster Vale", now), Some(PilotAlert::Tackle));
        assert_eq!(dock.alert_for("Aster Vale", now + TACKLE_DURATION), None);
        event.listener = Some("Mara Orin".into());
        dock.observe_log(&event, now);
        assert_eq!(dock.alert_for("Mara Orin", now), Some(PilotAlert::Combat));
        dock.clear_alerts();
        assert_eq!(dock.alert_for("Mara Orin", now), None);
    }

    #[test]
    fn multibox_eula_permission_loss_releases_all_activation_targets() {
        for status in [
            TccStatus::ScreenRecordingDenied,
            TccStatus::AccessibilityDenied,
        ] {
            let mut dock = DockStrip::default();
            let profiles = [linked("Aster Vale")];
            dock.update_windows(&[window(25, 410, "EVE - Sable Rook")], &profiles);
            dock.status = status;
            dock.text_only(&profiles);
            assert_eq!(dock.pilots()[0].name, "Sable Rook");
            assert_eq!(dock.pilots()[0].pid, 0);
            assert_eq!(dock.pilots()[0].window_id, 0);

            let mut cold = DockStrip {
                status,
                ..Default::default()
            };
            cold.text_only(&profiles);
            assert_eq!(cold.pilots()[0].name, "Aster Vale");
            assert_eq!(cold.pilots()[0].pid, 0);
            assert_eq!(cold.pilots()[0].window_id, 0);
        }
    }
}
