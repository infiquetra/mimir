//! In-flight HUD preferences, pilot-local receipts, and shared two-row telemetry.

#[cfg(test)]
mod tests {
    use crate::exploration::router::RouterEdge;
    use crate::storage::repositories::CharacterRow;
    use chrono::TimeDelta;

    use super::*;

    #[test]
    fn hud_pill_starts_hidden_and_transitions_through_layout_mode() {
        let mut hud = HudState::default();
        assert!(!hud.visible);
        assert!(hud.ignores_mouse_events());
        hud.toggle_layout_mode();
        assert!(hud.visible);
        assert!(!hud.ignores_mouse_events());
        hud.toggle_visible();
        assert!(!hud.visible);
        assert!(hud.ignores_mouse_events());
        hud.toggle_visible();
        assert!(hud.ignores_mouse_events());
    }

    #[test]
    fn hud_pill_restores_unplugged_monitor_and_defaults_for_invalid_records() {
        let monitor = MonitorBounds::FALLBACK_PRIMARY;
        let mut hud = HudState::default();
        let valid = r#"{"version":1,"x":-3200,"y":120,"width":420,"opacity":0.95,"preset":"session_timers"}"#;
        hud.restore_json(Some(valid), monitor);
        assert_eq!(hud.geometry(monitor).to_array(), [0.0, 120.0, 420.0, 56.0]);
        assert_eq!(hud.opacity, 0.95);
        assert_eq!(hud.preset, HudPreset::SessionTimers);
        assert!(hud.persisted_json_for(true).is_none());
        let mut restored = HudState::default();
        restored.restore_json(hud.persisted_json_for(false).as_deref(), monitor);
        assert_eq!(restored.geometry(monitor), hud.geometry(monitor));
        let secondary = MonitorBounds {
            x: -3840.0,
            width: 3840.0,
            ..monitor
        };
        restored.restore_json_on_monitors(Some(valid), &[monitor, secondary]);
        assert_eq!(restored.saved_position(), Some((-3200.0, 120.0)));
        for invalid in [
            "{",
            &valid.replace("\"version\":1", "\"version\":2"),
            &valid.replace("0.95", "0.0"),
        ] {
            hud.toggle_layout_mode();
            hud.restore_json(Some(invalid), monitor);
            let geometry = hud.geometry(monitor);
            assert_eq!([geometry.width, geometry.height], [360.0, 56.0]);
            assert!(geometry.x > monitor.width / 2.0);
            assert!(hud.ignores_mouse_events());
            assert_eq!(hud.preset, HudPreset::IntelProximity);
        }
    }

    #[test]
    fn hud_pill_toast_expires_at_eight_seconds_without_falling_back_to_old_receipts() {
        let mut state = AppState::new(true);
        let now = state.now_utc();
        state.hud.preset = HudPreset::ClipboardToast;
        let kind = ClipboardKind::ShipDna {
            ship: "Rifter".into(),
        };
        state.show_hud_clipboard_toast(&kind, now);
        state.clipboard_suggestion = Some(kind);
        let sde = Sde::load_bundled().unwrap();
        assert_eq!(state.hud_presentation(now, &sde, None).detail, "Rifter");
        assert_eq!(
            state
                .hud_presentation(now + TimeDelta::milliseconds(7_999), &sde, None)
                .detail,
            "Rifter"
        );
        for elapsed in [8, 9, 16] {
            assert_eq!(
                state
                    .hud_presentation(now + TimeDelta::seconds(elapsed), &sde, None)
                    .detail,
                "No recent clipboard card"
            );
        }
        state
            .hud
            .expire_clipboard_toast(now + TimeDelta::seconds(8));
        assert!(state.hud.active_toast_deadline(now).is_none());
    }

    fn notify(listener: &str, body: &str) -> LogEvent {
        LogEvent {
            source: LogSource::GameLog,
            kind: LogEventKind::Notify,
            timestamp: None,
            listener: Some(listener.into()),
            channel: None,
            speaker: None,
            body: body.into(),
        }
    }

    #[test]
    fn hud_pill_unresolved_identifiers_never_reach_any_strip() {
        use crate::app::state::{CharacterDetailData, LoadState, SkillsData};
        use crate::esi::models::{CharacterLocation, SkillQueueItem};
        let mut state = AppState::new(true);
        let now = state.now_utc();
        let sde = Sde::default();
        let id = 901_234_567;
        let graph = UniverseGraph::from_parts(
            vec![SystemNode {
                system_id: id,
                name: id.to_string(),
                region_id: 1,
                security: 0.0,
                position_m: [0.0; 3],
            }],
            vec![],
        );
        state.character_details = LoadState::Ready(CharacterDetailData {
            location: Ok(CharacterLocation {
                solar_system_id: id,
                ..Default::default()
            }),
            attributes: Ok(Default::default()),
            implants: Ok(vec![]),
            clones: Ok(Default::default()),
            standings: Ok(vec![]),
            ship: Ok(Default::default()),
            online: Ok(Default::default()),
        });
        state.skills = LoadState::Ready(SkillsData {
            queue: vec![SkillQueueItem {
                skill_id: id,
                finish_date: Some((now + TimeDelta::minutes(5)).to_rfc3339()),
                ..Default::default()
            }],
            ..Default::default()
        });
        for preset in HudPreset::ALL {
            state.hud.preset = preset;
            if preset == HudPreset::ClipboardToast {
                state.show_hud_clipboard_toast(
                    &ClipboardKind::ShipDna {
                        ship: id.to_string(),
                    },
                    now,
                );
            }
            let card = state.hud_presentation(now, &sde, Some(&graph));
            match preset {
                HudPreset::IntelProximity => assert!(card.title.contains("Unknown system")),
                HudPreset::SessionTimers => assert!(card.detail.contains("Unknown Skill")),
                HudPreset::ClipboardToast => assert_eq!(card.detail, "Unknown ship"),
            }
            for field in [card.title, card.detail] {
                assert!(!field.is_empty());
                assert!(!field.contains(&id.to_string()));
            }
        }
    }

    #[test]
    fn hud_pill_intel_uses_active_pilot_and_nearest_current_report() {
        let sde = Sde::load_bundled().unwrap();
        let mut state = AppState::new(true);
        state.characters.push(CharacterRow {
            character_id: 1,
            name: "Pilot A".into(),
            ..Default::default()
        });
        state.set_active_character(1);
        let now = state.now_utc();
        state.intel.seed_demo(now.timestamp());
        let graph = UniverseGraph::from_parts(
            vec![
                (30_000_142, "Jita", 10_000_002),
                (30_002_813, "Tama", 10_000_002),
                (30_005_196, "Ahbazon", 10_000_002),
                (31_000_001, "J055520", 11_000_001),
            ]
            .into_iter()
            .map(|(system_id, name, region_id)| SystemNode {
                system_id,
                name: name.into(),
                region_id,
                security: 0.0,
                position_m: [0.0; 3],
            })
            .collect(),
            vec![(0, 1), (1, 2)],
        );
        state.push_log_event(notify("Pilot A", "Jumping from Perimeter to Jita"));
        state.push_log_event(notify("Pilot B", "Jumping from Jita to Ahbazon"));
        let display = state.hud_presentation(now, &sde, Some(&graph));
        assert_eq!(display.title, "Intel · Jita");
        assert_eq!(display.detail, "Tama · 1 jump · 12m ago");
        let after_decay = state.hud_presentation(now + TimeDelta::minutes(30), &sde, Some(&graph));
        assert_eq!(after_decay.detail, "No recent hostile reports");

        state.push_log_event(notify("Pilot A", "Jumping from Jita to J055520"));
        state.exploration_chain_edges.push(RouterEdge::wormhole(
            31_000_001,
            30_000_142,
            "N110",
            Some(20_000_000),
            Some(now.timestamp() + 60),
        ));
        let chain = state.hud_presentation(now, &sde, Some(&graph));
        assert_eq!(chain.title, "Intel · J055520");
        assert_eq!(chain.detail, "1 exit · 20000 t/jump cap");
        let closed = state.hud_presentation(now + TimeDelta::minutes(1), &sde, Some(&graph));
        assert_eq!(closed.detail, "No active chain");
    }
}
use std::collections::{HashMap, VecDeque};

use chrono::{DateTime, TimeDelta, Utc};
use egui::Color32;
use serde::{Deserialize, Serialize};

use crate::app::state::AppState;
use crate::app::viewports::{MonitorBounds, ViewportGeometry};
use crate::combat_aar::{parse_log_event, DamageDirection};
use crate::daemon::{ClipboardKind, LogEvent, LogEventKind, LogSource};
use crate::exploration::router::EdgeKind;
use crate::names::sde::Sde;
use crate::starmap::graph::{SystemNode, UniverseGraph};
use crate::starmap::intel_fusion::{parse_log_timestamp, FeedEntry};
use crate::ui::tokens::TOKENS;

const GEOMETRY_VERSION: u8 = 1;
const TOAST_LIFETIME: TimeDelta = TimeDelta::seconds(8);
const COMBAT_WINDOW_SECONDS: i64 = 10;
const MINING_WINDOW_SECONDS: i64 = 120;
/// Preserve readable muted text over mixed dark and bright backdrops.
pub const HUD_MIN_OPACITY: f32 = 0.95;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudPreset {
    #[default]
    IntelProximity,
    SessionTimers,
    ClipboardToast,
}

impl HudPreset {
    pub const ALL: [Self; 3] = [
        Self::IntelProximity,
        Self::SessionTimers,
        Self::ClipboardToast,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::IntelProximity => "Intel and proximity",
            Self::SessionTimers => "Session and timers",
            Self::ClipboardToast => "Clipboard cards",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedHud {
    version: u8,
    x: f32,
    y: f32,
    width: f32,
    opacity: f32,
    preset: HudPreset,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HudPresentation {
    pub title: String,
    pub detail: String,
    pub layout_mode: bool,
    pub accent: Color32,
    pub clipboard_toast: bool,
}

#[derive(Debug)]
struct ClipboardToast {
    title: &'static str,
    detail: String,
    received_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct HudState {
    pub visible: bool,
    pub layout_mode: bool,
    pub preset: HudPreset,
    pub opacity: f32,
    pub enable_layout_shortcut: bool,
    pub layout_shortcut_unavailable: bool,
    geometry: Option<ViewportGeometry>,
    clipboard_toast: Option<ClipboardToast>,
    // The shared daemon ring survives pilot changes for the fleet ledger.
    // Fence HUD reads to receipts after the most recent pilot transition.
    log_event_start: usize,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            visible: false,
            layout_mode: false,
            preset: HudPreset::default(),
            opacity: 1.0,
            enable_layout_shortcut: false,
            layout_shortcut_unavailable: false,
            geometry: None,
            clipboard_toast: None,
            log_event_start: 0,
        }
    }
}

impl HudState {
    pub fn toggle_visible(&mut self) {
        self.visible = !self.visible;
        self.layout_mode &= self.visible;
        tracing::debug!(
            "[UI] tactical HUD visibility changed visible={}",
            self.visible
        );
    }

    pub fn toggle_layout_mode(&mut self) {
        self.layout_mode = !self.layout_mode;
        self.visible |= self.layout_mode;
        tracing::debug!(
            "[UI] tactical HUD layout mode changed enabled={}",
            self.layout_mode
        );
    }

    pub fn ignores_mouse_events(&self) -> bool {
        !self.layout_mode
    }

    pub fn geometry(&self, monitor: MonitorBounds) -> ViewportGeometry {
        let monitor = usable_monitor(monitor);
        let geometry = self.geometry.unwrap_or_else(|| {
            ViewportGeometry::new(
                monitor.x + monitor.width - TOKENS.hud_width - TOKENS.hud_padding_x,
                monitor.y + TOKENS.hud_padding_x,
                TOKENS.hud_width,
                TOKENS.hud_height,
            )
        });
        clamp_geometry(geometry, monitor)
    }

    pub fn set_geometry(&mut self, geometry: ViewportGeometry, monitor: MonitorBounds) {
        if valid_geometry(geometry) {
            self.geometry = Some(clamp_geometry(geometry, usable_monitor(monitor)));
        }
    }

    pub fn restore_json(&mut self, json: Option<&str>, monitor: MonitorBounds) {
        self.restore_json_on_monitors(json, &[monitor]);
    }

    pub fn saved_position(&self) -> Option<(f32, f32)> {
        self.geometry.map(|geometry| (geometry.x, geometry.y))
    }

    /// Only allow resizing after the native display has supplied real bounds.
    #[cfg(target_os = "macos")]
    pub(crate) fn layout_width(&mut self) -> Option<&mut f32> {
        self.geometry
            .as_mut()
            .filter(|_| self.layout_mode)
            .map(|g| &mut g.width)
    }

    pub fn restore_json_on_monitors(&mut self, json: Option<&str>, monitors: &[MonitorBounds]) {
        self.layout_mode = false;
        self.geometry = None;
        self.preset = HudPreset::default();
        self.opacity = 1.0;
        let Some(json) = json else {
            return;
        };
        let valid = serde_json::from_str::<SavedHud>(json)
            .ok()
            .and_then(|saved| {
                let geometry =
                    ViewportGeometry::new(saved.x, saved.y, saved.width, TOKENS.hud_height);
                (saved.version == GEOMETRY_VERSION
                    && valid_geometry(geometry)
                    && (HUD_MIN_OPACITY..=1.0).contains(&saved.opacity))
                .then_some((geometry, saved))
            });
        if let Some((geometry, saved)) = valid {
            let monitor = monitors
                .iter()
                .copied()
                .find(|monitor| {
                    (monitor.x..monitor.x + monitor.width).contains(&geometry.x)
                        && (monitor.y..monitor.y + monitor.height).contains(&geometry.y)
                })
                .or_else(|| monitors.first().copied())
                .unwrap_or(MonitorBounds::FALLBACK_PRIMARY);
            self.set_geometry(geometry, monitor);
            self.preset = saved.preset;
            self.opacity = saved.opacity;
        } else {
            tracing::debug!("[UI] using default tactical HUD preferences after invalid restore");
        }
    }

    pub fn persisted_json_for(&self, demo: bool) -> Option<String> {
        if demo {
            return None;
        }
        let geometry = self
            .geometry
            .unwrap_or_else(|| self.geometry(MonitorBounds::FALLBACK_PRIMARY));
        serde_json::to_string(&SavedHud {
            version: GEOMETRY_VERSION,
            x: geometry.x,
            y: geometry.y,
            width: geometry.width,
            opacity: self.effective_opacity(),
            preset: self.preset,
        })
        .ok()
    }

    pub fn effective_opacity(&self) -> f32 {
        if (HUD_MIN_OPACITY..=1.0).contains(&self.opacity) {
            self.opacity
        } else {
            1.0
        }
    }

    pub(crate) fn clear_pilot_payload(&mut self, log_event_count: usize) {
        self.clipboard_toast = None;
        self.log_event_start = log_event_count;
        tracing::debug!("[UI] cleared tactical HUD pilot payload");
    }

    pub(crate) fn show_clipboard_toast(&mut self, kind: &ClipboardKind, now: DateTime<Utc>) {
        let (title, detail) = match kind {
            ClipboardKind::EftFit { ship } | ClipboardKind::ShipDna { ship } => (
                "Ship fitting",
                resolved_name(ship).unwrap_or("Unknown ship").to_owned(),
            ),
            ClipboardKind::SurveyScan { rows } => ("Survey scan", format!("{rows} ore rows")),
            ClipboardKind::DirectionalScan(scan) => (
                "Directional scan",
                format!("{} on grid · {} off grid", scan.on_grid, scan.off_grid),
            ),
            ClipboardKind::LocalPilots(delta) => (
                "Local pilots",
                format!(
                    "{} pilots · {} joined · {} left",
                    delta.pilots, delta.joined, delta.left
                ),
            ),
            ClipboardKind::ProbeScan(scan) => {
                ("Probe scan", format!("{} scan rows", scan.rows().len()))
            }
            ClipboardKind::Inventory(items) => ("Loot", format!("{} item types", items.len())),
            ClipboardKind::Ignored => return,
        };
        let Some(expires_at) = now.checked_add_signed(TOAST_LIFETIME) else {
            return;
        };
        self.clipboard_toast = Some(ClipboardToast {
            title,
            detail,
            received_at: now,
            expires_at,
        });
        tracing::debug!(
            "[UI] tactical HUD clipboard card received kind={}",
            kind.variant_name()
        );
    }

    fn active_toast(&self, now: DateTime<Utc>) -> Option<&ClipboardToast> {
        self.clipboard_toast
            .as_ref()
            .filter(|toast| (toast.received_at..toast.expires_at).contains(&now))
    }

    pub fn active_toast_deadline(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.active_toast(now).map(|toast| toast.expires_at)
    }

    pub fn expire_clipboard_toast(&mut self, now: DateTime<Utc>) {
        if self
            .clipboard_toast
            .as_ref()
            .is_some_and(|toast| now >= toast.expires_at)
        {
            self.clipboard_toast = None;
            tracing::debug!("[UI] tactical HUD clipboard card expired");
        }
    }

    pub(crate) fn presentation(
        &self,
        state: &AppState,
        now: DateTime<Utc>,
        sde: &Sde,
        graph: Option<&UniverseGraph>,
    ) -> HudPresentation {
        let toast = self.active_toast(now);
        let (title, detail, accent) = if let Some(toast) = toast {
            (
                toast.title.to_owned(),
                toast.detail.clone(),
                TOKENS.cyan_telemetry,
            )
        } else {
            match self.preset {
                HudPreset::IntelProximity => {
                    intel_rows(state, self.pilot_events(state), now.timestamp(), graph)
                }
                HudPreset::SessionTimers => session_rows(state, self.pilot_events(state), now, sde),
                HudPreset::ClipboardToast => (
                    self.preset.label().into(),
                    "No recent clipboard card".into(),
                    TOKENS.text_primary,
                ),
            }
        };
        HudPresentation {
            title,
            detail,
            layout_mode: self.layout_mode,
            accent,
            clipboard_toast: toast.is_some(),
        }
    }

    fn pilot_events<'a>(
        &self,
        state: &'a AppState,
    ) -> impl DoubleEndedIterator<Item = &'a LogEvent> {
        let start = state.recent_log_events.len().saturating_sub(
            state
                .hud_log_event_count()
                .saturating_sub(self.log_event_start),
        );
        let pilot = state.active_character().map(|pilot| pilot.name.as_str());
        state.recent_log_events[start..]
            .iter()
            .filter(move |event| {
                event.source == LogSource::GameLog
                    && event.listener.as_deref() == pilot
                    && pilot.is_some()
            })
    }
}

fn usable_monitor(monitor: MonitorBounds) -> MonitorBounds {
    if [monitor.x, monitor.y, monitor.width, monitor.height]
        .into_iter()
        .all(f32::is_finite)
        && monitor.width > 0.0
        && monitor.height > 0.0
    {
        monitor
    } else {
        MonitorBounds::FALLBACK_PRIMARY
    }
}

fn valid_geometry(geometry: ViewportGeometry) -> bool {
    [geometry.x, geometry.y, geometry.width]
        .into_iter()
        .all(f32::is_finite)
        && geometry.width > 0.0
}

// Standard pop-outs have a larger minimum than this panel. Use the same
// logical monitor rectangle with the dimensions of the compact surface.
fn clamp_geometry(geometry: ViewportGeometry, monitor: MonitorBounds) -> ViewportGeometry {
    let width = geometry
        .width
        .clamp(TOKENS.hud_min_width.min(monitor.width), monitor.width);
    let height = TOKENS.hud_height.min(monitor.height);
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

fn resolved_name(name: &str) -> Option<&str> {
    let name = name.trim();
    name.chars().any(char::is_alphabetic).then_some(name)
}

fn location_from_log(event: &LogEvent) -> Option<&str> {
    if event.kind != LogEventKind::Notify {
        return None;
    }
    let (_, destination) = event
        .body
        .strip_prefix("Jumping from ")?
        .split_once(" to ")?;
    resolved_name(destination.trim_end_matches('.'))
}

fn intel_rows<'a>(
    state: &AppState,
    events: impl DoubleEndedIterator<Item = &'a LogEvent>,
    now: i64,
    graph: Option<&UniverseGraph>,
) -> (String, String, Color32) {
    let unknown = || {
        (
            HudPreset::IntelProximity.label().into(),
            "Pilot system unavailable".into(),
            TOKENS.text_primary,
        )
    };
    let logged = events.rev().filter_map(location_from_log).next();
    let fallback = state
        .character_details
        .as_ready()
        .and_then(|detail| detail.location.as_ref().ok())
        .map(|location| location.solar_system_id);
    if logged.is_none() && fallback.is_none() {
        return unknown();
    }
    let bundled;
    let graph = match graph {
        Some(graph) => graph,
        None => {
            bundled = UniverseGraph::shared_bundled();
            let Some(graph) = bundled.as_deref() else {
                return unknown();
            };
            graph
        }
    };
    let origin = logged
        .and_then(|name| {
            graph
                .nodes()
                .iter()
                .find(|node| node.name.eq_ignore_ascii_case(name))
        })
        .and_then(|node| graph.index_of(node.system_id))
        .or_else(|| graph.index_of(fallback?));
    let Some((origin, node)) = origin.and_then(|index| graph.node(index).map(|node| (index, node)))
    else {
        return unknown();
    };
    let system = resolved_name(&node.name).unwrap_or("Unknown system");
    let (mut detail, accent) = match nearest_report(state, graph, origin, now) {
        Some((jumps, entry)) => {
            let name = resolved_name(&entry.report.system_name).unwrap_or("Unknown system");
            let age = compact_time(now.saturating_sub(entry.report.at_unix));
            let noun = if jumps == 1 { "jump" } else { "jumps" };
            let accent = if entry.score >= 0.45 {
                TOKENS.warning
            } else {
                TOKENS.text_primary
            };
            (Some(format!("{name} · {jumps} {noun} · {age} ago")), accent)
        }
        None => (None, TOKENS.text_primary),
    };
    if node.is_wormhole_space() {
        let chain = chain_status(state, node, now);
        match &mut detail {
            Some(detail) => {
                detail.push_str(" · ");
                detail.push_str(&chain);
            }
            None => detail = Some(chain),
        }
    }
    (
        format!("Intel · {system}"),
        detail.unwrap_or_else(|| "No recent hostile reports".into()),
        accent,
    )
}

fn nearest_report(
    state: &AppState,
    graph: &UniverseGraph,
    origin: u32,
    now: i64,
) -> Option<(usize, FeedEntry)> {
    let mut reports: HashMap<_, _> = state
        .intel
        .feed(now)
        .into_iter()
        .filter(|entry| entry.score > 0.0 && !entry.report.clear)
        .filter_map(|entry| Some((graph.index_of(entry.report.system_id)?, entry)))
        .collect();
    if reports.is_empty() {
        return None;
    }
    let mut visited = vec![false; graph.nodes().len()];
    visited[origin as usize] = true;
    let mut queue = VecDeque::from([(origin, 0)]);
    while let Some((index, jumps)) = queue.pop_front() {
        if let Some(entry) = reports.remove(&index) {
            return Some((jumps, entry));
        }
        for &neighbor in graph.gate_neighbors(index) {
            if !visited[neighbor as usize] {
                visited[neighbor as usize] = true;
                queue.push_back((neighbor, jumps + 1));
            }
        }
    }
    None
}

fn chain_status(state: &AppState, node: &SystemNode, now: i64) -> String {
    let mut count = 0;
    let mut lowest_limit: Option<i64> = None;
    let mut unknown = false;
    for edge in state.exploration_chain_edges.iter().filter(|edge| {
        edge.kind == EdgeKind::Wormhole
            && edge.verified
            && !edge.is_expired(now)
            && (edge.from_id == node.system_id || edge.to_id == node.system_id)
    }) {
        count += 1;
        if let Some(limit) = edge.effective_max_jump_mass_kg() {
            lowest_limit = Some(lowest_limit.map_or(limit, |current| current.min(limit)));
        } else {
            unknown = true;
        }
    }
    let exits = if count == 1 { "exit" } else { "exits" };
    match (count, lowest_limit, unknown) {
        (0, _, _) => "No active chain".into(),
        (_, Some(kg), false) => format!("{count} {exits} · {:.0} t/jump cap", kg as f64 / 1000.0),
        _ => format!("{count} {exits} · mass limit unknown"),
    }
}

fn session_rows<'a>(
    state: &AppState,
    events: impl Iterator<Item = &'a LogEvent>,
    now: DateTime<Utc>,
    sde: &Sde,
) -> (String, String, Color32) {
    let (mut incoming, mut outgoing) = (0_i64, 0_i64);
    let mut mining_age = None;
    let mut hold_full = false;
    for event in events {
        let Some(at) = event.timestamp.as_deref().and_then(parse_log_timestamp) else {
            continue;
        };
        let age = now.timestamp().saturating_sub(at);
        if !(0..MINING_WINDOW_SECONDS).contains(&age) {
            continue;
        }
        match event.kind {
            LogEventKind::Combat if age < COMBAT_WINDOW_SECONDS => {
                if let Some(damage) = parse_log_event(event) {
                    let total = match damage.direction {
                        DamageDirection::Incoming => &mut incoming,
                        DamageDirection::Outgoing => &mut outgoing,
                    };
                    *total = total.saturating_add(damage.amount_tenths);
                }
            }
            LogEventKind::Mining => {
                mining_age = Some(mining_age.map_or(age, |old: i64| old.min(age)))
            }
            LogEventKind::Notify => {
                hold_full |= [
                    "your ore hold is full",
                    "your mining hold is full",
                    "your cargo hold is full",
                ]
                .iter()
                .any(|message| {
                    event.body.eq_ignore_ascii_case(message)
                        || event
                            .body
                            .strip_suffix('.')
                            .is_some_and(|body| body.eq_ignore_ascii_case(message))
                });
            }
            _ => {}
        }
    }
    if incoming > 0 || outgoing > 0 {
        let scale = COMBAT_WINDOW_SECONDS as f64 * 10.0;
        return (
            "Combat pressure".into(),
            format!(
                "{:.0} DPS out · {:.0} DPS in",
                outgoing as f64 / scale,
                incoming as f64 / scale
            ),
            TOKENS.warning,
        );
    }
    if hold_full {
        return (
            "Mining hold alert".into(),
            "Hold full reported".into(),
            TOKENS.warning,
        );
    }
    if let Some(age) = mining_age {
        return (
            "Mining session".into(),
            format!("Last mining yield {} ago", compact_time(age)),
            TOKENS.cyan_telemetry,
        );
    }
    if let Some((remaining, skill)) = state.skills.as_ready().and_then(|skills| {
        skills
            .queue
            .iter()
            .filter_map(|skill| {
                let end = DateTime::parse_from_rfc3339(skill.finish_date.as_deref()?)
                    .ok()?
                    .with_timezone(&Utc);
                (end > now).then_some(((end - now).num_seconds(), skill.skill_id))
            })
            .min()
    }) {
        let name = sde.skill_name_quiet(skill);
        return (
            "Next skill".into(),
            format!(
                "{} · {} left",
                resolved_name(&name).unwrap_or("Unknown skill"),
                compact_time(remaining)
            ),
            TOKENS.cyan_telemetry,
        );
    }
    (
        HudPreset::SessionTimers.label().into(),
        "No active timer".into(),
        TOKENS.text_primary,
    )
}

fn compact_time(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds / 60) % 60)
    }
}
