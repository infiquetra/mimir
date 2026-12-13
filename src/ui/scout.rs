//! Shared public connection controls for Exploration and Star Map.

use crate::app::{scout::ScoutStatus, state::AppState};
use crate::exploration::evescout::{EveScoutConnection, EveScoutSnapshot};
use crate::starmap::UniverseGraph;
use egui::RichText;

use super::tokens::TOKENS;

const ENABLE_LABEL: &str = "Use EVE-Scout public connections";
const CONFIRM_LABEL: &str = "Confirm in game before travel";

pub fn show(ui: &mut egui::Ui, state: &mut AppState, graph: &UniverseGraph) {
    if state.demo && !state.scout.enabled {
        return;
    }
    if ui
        .add_enabled_ui(!state.demo, |ui| {
            ui.checkbox(&mut state.scout.enabled, ENABLE_LABEL)
                .on_hover_text("Reports from the public Thera and Turnur connection list")
        })
        .inner
        .changed()
    {
        if !state.scout.enabled {
            state.disable_scout();
        }
        ui.ctx().request_repaint();
        tracing::debug!(
            "[EXPLORE] EVE-Scout opt-in changed enabled={}",
            state.scout.enabled
        );
    }
    if !state.scout.enabled {
        return;
    }
    if state.demo {
        ui.label(compact("Offline EVE-Scout example"));
    }

    let now = state.now_utc().timestamp();
    let snapshot = state.exploration_snapshot.as_ref();
    let message = match state.scout.status {
        ScoutStatus::Disabled => Some(("Waiting to update EVE-Scout", TOKENS.text_muted)),
        ScoutStatus::Refreshing => Some(("Updating EVE-Scout", TOKENS.text_muted)),
        ScoutStatus::Ready if snapshot.is_none_or(|snap| snap.connections.is_empty()) => {
            Some(("No public connections reported", TOKENS.text_muted))
        }
        ScoutStatus::Ready
            if snapshot.is_some_and(|snap| {
                snap.connections
                    .iter()
                    .all(|report| now >= report.fresh_until(snap.fetched_at))
            }) =>
        {
            Some(("No recent reports for routing", TOKENS.warning))
        }
        ScoutStatus::Ready => None,
        ScoutStatus::Unavailable => Some(("EVE-Scout unavailable", TOKENS.warning)),
        ScoutStatus::Throttled => Some(("EVE-Scout delayed", TOKENS.warning)),
        ScoutStatus::Permission => Some(("EVE-Scout source permission unverified", TOKENS.warning)),
        ScoutStatus::Unsupported => Some(("EVE-Scout response unsupported", TOKENS.warning)),
    };
    if let Some((message, color)) = message {
        ui.label(compact(message).color(color));
    }
    if matches!(state.scout.status, ScoutStatus::Throttled) {
        if let Some(retry) = state.scout.retry_at.and_then(utc_label) {
            ui.label(compact(format!("Retry at {retry}")));
        }
    }
    if let Some(snapshot) = snapshot {
        show_reports(ui, graph, state.scout.status, snapshot, now);
    }
}

fn show_reports(
    ui: &mut egui::Ui,
    graph: &UniverseGraph,
    status: ScoutStatus,
    snapshot: &EveScoutSnapshot,
    now: i64,
) {
    if let Some(fetched) = utc_label(snapshot.fetched_at) {
        let label = if status == ScoutStatus::Ready {
            "Retrieved"
        } else {
            "Last complete update"
        };
        ui.label(compact(format!("{label} {fetched}")));
    }
    if snapshot.connections.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(
        RichText::new(format!("Public reports ({})", snapshot.connections.len()))
            .font(TOKENS.typography.body_font()),
    )
    .id_salt("evescout-public-reports")
    .show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt("evescout-reports")
            .max_height(132.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for report in &snapshot.connections {
                    report_row(ui, graph, report, snapshot.fetched_at, now);
                }
            });
    });
}

pub fn route_summary(ui: &mut egui::Ui, state: &AppState) {
    let Some(route) = state.exploration_route_result.as_ref() else {
        return;
    };
    if route.public_keys.is_empty() || !state.scout.enabled {
        return;
    }

    let route_jumps = jumps(route.jumps());
    let comparison = match route.gate_jumps {
        Some(gates) => {
            let difference = match gates.cmp(&route.jumps()) {
                std::cmp::Ordering::Greater => format!("{} saved", jumps(gates - route.jumps())),
                std::cmp::Ordering::Equal => "Same jump count".to_owned(),
                std::cmp::Ordering::Less => format!("{} more", jumps(route.jumps() - gates)),
            };
            format!("{route_jumps} with EVE-Scout · {gates} by gates · {difference}")
        }
        None => format!("{route_jumps} with EVE-Scout · No route by gates"),
    };
    ui.colored_label(TOKENS.cyan_telemetry, comparison);

    let (Some(snapshot), Some(graph)) = (&state.exploration_snapshot, state.gate_graph()) else {
        ui.colored_label(TOKENS.warning, CONFIRM_LABEL);
        return;
    };
    let now = state.now_utc().timestamp();
    egui::ScrollArea::vertical()
        .id_salt("evescout-route-reports")
        .max_height(132.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for key in &route.public_keys {
                if let Some(report) = snapshot
                    .connections
                    .iter()
                    .find(|row| &row.record_key == key)
                {
                    report_row(ui, &graph, report, snapshot.fetched_at, now);
                } else {
                    ui.colored_label(TOKENS.warning, CONFIRM_LABEL);
                }
            }
        });
}

fn report_row(
    ui: &mut egui::Ui,
    graph: &UniverseGraph,
    report: &EveScoutConnection,
    fetched_at: i64,
    now: i64,
) {
    let hub = graph
        .system_name(report.hub_system_id)
        .unwrap_or("Unknown system");
    let far = graph
        .system_name(report.far_system_id)
        .unwrap_or("Unknown system");
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(format!("{hub} / {far}")).strong());
        if let (Some(here), Some(there)) = (&report.hub_signature, &report.far_signature) {
            ui.label(compact(format!("{here} / {there}")).font(TOKENS.typography.mono_font()));
        }
        if let Some(size) = &report.max_ship_size {
            ui.label(compact(format!(
                "Max size {} · Mass not reported",
                size.label()
            )));
        }
        ui.label(compact(CONFIRM_LABEL).color(TOKENS.warning));
    });
    let expiry = match report.expires_at.and_then(utc_label) {
        Some(expiry) => format!("Expires {expiry}"),
        None => "Expiry not reported".to_owned(),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(
            compact(format!(
                "EVE-Scout · Reported {} ago",
                age(now.saturating_sub(report.reported_at))
            ))
            .font(TOKENS.typography.mono_font()),
        );
        ui.label(compact(expiry).font(TOKENS.typography.mono_font()));
        if report.expires_at.is_some_and(|expiry| now >= expiry) {
            ui.label(compact("Report expired · View only").color(TOKENS.warning));
        } else if now >= report.hard_expiry(fetched_at) {
            ui.label(compact("Report too old for routing").color(TOKENS.warning));
        } else if now >= report.fresh_until(fetched_at) {
            ui.label(compact("Stale report · Excluded by default").color(TOKENS.warning));
        }
    });
}

fn compact(text: impl Into<String>) -> RichText {
    RichText::new(text)
        .font(TOKENS.typography.small_font())
        .color(TOKENS.text_muted)
}

fn utc_label(unix: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|time| time.format("%Y-%m-%d %H:%M UTC").to_string())
}

fn age(seconds: i64) -> String {
    match seconds {
        86_400.. => format!("{} d {} h", seconds / 86_400, (seconds / 3600) % 24),
        3600.. => format!("{} h {} min", seconds / 3600, (seconds / 60) % 60),
        60.. => format!("{} min", seconds / 60),
        _ => format!("{} s", seconds.max(0)),
    }
}

fn jumps(count: u32) -> String {
    let unit = if count == 1 { "jump" } else { "jumps" };
    format!("{count} {unit}")
}
