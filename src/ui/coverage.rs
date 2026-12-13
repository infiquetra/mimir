//! Shared decision coverage for the active pilot and Pantry's linked pilots.

use chrono::{DateTime, Utc};
use egui::RichText;

use super::{tokens::TOKENS, widgets};
use crate::app::state::{market_region_name, AppState};
use crate::storage::coverage::{Record, Source, Status};

/// Render evidence already in state. Only an explicit action requests recovery.
pub fn show(ui: &mut egui::Ui, state: &mut AppState, assets_only: bool) {
    panel(ui, state, assets_only.then_some(Source::Assets));
}

pub(super) fn show_training(ui: &mut egui::Ui, state: &mut AppState) {
    panel(ui, state, Some(Source::Skills));
}

fn panel(ui: &mut egui::Ui, state: &mut AppState, linked: Option<Source>) {
    if state.demo && state.coverage.records.is_empty() {
        return;
    }
    let now = state.now_utc().timestamp();

    let pilots = if linked.is_some() {
        state.characters.as_slice()
    } else {
        state
            .active_character()
            .map_or(&[][..], std::slice::from_ref)
    };
    if pilots.is_empty() {
        return;
    }

    let market = state.market_selected_type_id.map(|type_id| Source::Market {
        region: state.market_region_id,
        type_id,
    });
    let dashboard_sources = [
        Some(Source::Skills),
        Some(Source::Assets),
        Some(Source::Jobs),
        market,
    ];
    let pantry_sources = [linked];
    let sources = if linked.is_some() {
        pantry_sources.as_slice()
    } else {
        dashboard_sources.as_slice()
    };
    let mut included = 0;
    let mut total = 0;
    for pilot in pilots {
        for source in sources.iter().flatten().copied() {
            included += usize::from(state.source_current(pilot.character_id, source));
            total += 1;
        }
    }

    let summary = if linked == Some(Source::Skills) {
        format!("Skill coverage · {included} of {total} pilots included")
    } else if linked.is_some() {
        format!("Asset coverage · {included} of {total} pilots included")
    } else {
        format!("Data coverage · {included} of {total} sources current")
    };
    let (bg, ink) = badge_colors(if included == total {
        Status::Complete
    } else {
        Status::Partial
    });
    let details_id = ui.make_persistent_id(("decision_coverage_details", linked));
    let mut expanded = ui.data(|data| data.get_temp::<bool>(details_id).unwrap_or(false));
    ui.horizontal_wrapped(|ui| {
        widgets::badge(ui, &summary, bg, ink);
        if ui.toggle_value(&mut expanded, "Coverage details").changed() {
            ui.data_mut(|data| data.insert_temp(details_id, expanded));
        }
    });
    if !expanded {
        return;
    }

    let mut action = None;
    egui::Frame::new()
        .fill(TOKENS.bg_panel)
        .stroke(egui::Stroke::new(1.0, TOKENS.stroke_hairline))
        .corner_radius(TOKENS.radius_card)
        .inner_margin(TOKENS.spacing_item_x)
        .show(ui, |ui| {
            ui.take_available_width();
            for (index, pilot) in pilots.iter().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                ui.label(
                    RichText::new(&pilot.name)
                        .font(TOKENS.typography.body_font())
                        .color(TOKENS.text_primary)
                        .strong(),
                );
                ui.indent(pilot.character_id, |ui| {
                    for source in sources.iter().flatten().copied() {
                        let evidence = Evidence::new(state, pilot.character_id, source);
                        let pilot_name = linked.map(|_| pilot.name.as_str());
                        if let Source::Market { region, .. } = source {
                            let item = state
                                .market_selected_type_name
                                .as_deref()
                                .unwrap_or("Unknown Item");
                            let region = market_region_name(region).unwrap_or("Unknown Region");
                            muted_label(ui, &format!("{item} · {region}"));
                        }
                        if show_evidence(ui, &evidence, now, pilot_name, !state.demo) {
                            action = Some((pilot.character_id, source));
                        }
                    }
                    if linked.is_none() && market.is_none() {
                        muted_label(ui, "Market book · no item selected");
                    }
                });
            }
        });
    if let Some((owner, source)) = action {
        tracing::debug!(
            "[ESI] requested coverage recovery for {}",
            source_label(source)
        );
        state.coverage.action = Some((owner, source));
    }
}

struct Evidence<'a> {
    source: Source,
    status: Status,
    record: Option<&'a Record>,
    pending: bool,
}

impl<'a> Evidence<'a> {
    fn new(state: &'a AppState, owner: i64, source: Source) -> Self {
        Self {
            source,
            status: state.coverage_status(owner, source),
            record: state.coverage.records.get(&(owner, source)),
            pending: state.coverage.pending(owner, source),
        }
    }
}

fn show_evidence(
    ui: &mut egui::Ui,
    evidence: &Evidence<'_>,
    now: i64,
    pilot: Option<&str>,
    allow_action: bool,
) -> bool {
    let status = evidence.status;
    let record = evidence.record;
    let needs_access = matches!(status, Status::MissingScope | Status::Revoked);
    let (label, reason) = match status {
        Status::Complete => ("Complete", None),
        Status::GenuineEmpty => ("Confirmed empty", None),
        Status::MissingScope => (
            "Access required",
            Some("Grant access to include this source."),
        ),
        Status::Revoked => ("Access revoked", Some("Excluded since access was removed.")),
        Status::Stale => ("Stale", Some("The last complete result is out of date.")),
        Status::Partial => (
            "Incomplete pages",
            Some("The last check did not return every page."),
        ),
        Status::Offline => ("Offline", Some("Could not reach EVE to check this source.")),
        Status::WaitingToRetry => (
            "Waiting to retry",
            Some("EVE asked Vardis to wait before checking again."),
        ),
        Status::Failed if record.is_none() => {
            ("Not checked", Some("No complete result has been recorded."))
        }
        Status::Failed => ("Check failed", Some("The last check could not complete.")),
    };
    let mut clicked = false;
    ui.horizontal_wrapped(|ui| {
        let (bg, ink) = badge_colors(status);
        widgets::badge(
            ui,
            &format!("{} · {label}", source_label(evidence.source)),
            bg,
            ink,
        );
        if let Some(reason) = reason {
            muted_label(ui, reason);
        }
        if evidence.pending {
            muted_label(ui, "Checking…");
        } else if !is_current(status) {
            let action = action_label(evidence.source, needs_access, pilot);
            let allowed = allow_action && (needs_access || retry_allowed(record, now));
            clicked = ui.add_enabled(allowed, egui::Button::new(action)).clicked();
        }
    });

    ui.horizontal_wrapped(|ui| {
        let observed = record
            .filter(|_| !needs_access)
            .and_then(|record| record.observed_at);
        if let Some(observed) = observed {
            let age = widgets::format_countdown(now.saturating_sub(observed));
            telemetry_label(ui, format!("Last complete {} · {age} ago", utc(observed)));
        } else {
            muted_label(ui, "No complete observation");
        }
        if let Some(record) = record {
            if !needs_access {
                if let Some(expected) = record.expected {
                    telemetry_label(ui, format!("Pages {}/{}", record.pages, expected));
                } else if record.pages > 0 {
                    telemetry_label(ui, format!("Pages {}", record.pages));
                }
                if let Some(expires) = record.expires_at {
                    telemetry_label(ui, format!("Cache expiry {}", utc(expires)));
                }
                if let Some(retry) = record.retry_at {
                    telemetry_label(ui, format!("Retry after {}", utc(retry)));
                }
            }
            if record.completed_at > 0 {
                telemetry_label(ui, format!("Checked {}", utc(record.completed_at)));
            } else if record.requested_at > 0 {
                telemetry_label(ui, format!("Requested {}", utc(record.requested_at)));
            }
        }
    });
    clicked
}

fn is_current(status: Status) -> bool {
    matches!(status, Status::Complete | Status::GenuineEmpty)
}

fn badge_colors(status: Status) -> (egui::Color32, egui::Color32) {
    match status {
        Status::Complete | Status::GenuineEmpty => (TOKENS.positive_bg, TOKENS.positive),
        Status::MissingScope | Status::Revoked | Status::Failed => {
            (TOKENS.negative_bg, TOKENS.negative)
        }
        Status::Stale | Status::Partial | Status::WaitingToRetry => {
            (TOKENS.warning_bg, TOKENS.warning)
        }
        Status::Offline => (TOKENS.bg_card_elevated, TOKENS.text_muted),
    }
}

fn source_label(source: Source) -> &'static str {
    match source {
        Source::Skills => "Skills",
        Source::Assets => "Assets",
        Source::Jobs => "Industry jobs",
        Source::Market { .. } => "Market book",
    }
}

fn action_label(source: Source, needs_access: bool, pilot: Option<&str>) -> String {
    let source = match source {
        Source::Skills => "skills",
        Source::Assets => "assets",
        Source::Jobs => "industry jobs",
        Source::Market { .. } => "market book",
    };
    let mut label = if needs_access {
        format!("Request access to {source}")
    } else {
        format!("Retry {source}")
    };
    if let Some(pilot) = pilot {
        label.push_str(" for ");
        label.push_str(pilot);
    }
    label
}

fn retry_allowed(record: Option<&Record>, now: i64) -> bool {
    record.is_none_or(|record| {
        record.retry_at.is_none_or(|retry| retry <= now)
            && record.expires_at.is_none_or(|expires| expires <= now)
    })
}

fn utc(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp(timestamp, 0)
        .map(|date| date.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "(unknown time)".to_string())
}

fn telemetry_label(ui: &mut egui::Ui, text: String) {
    ui.label(widgets::numeric_text(text).color(TOKENS.text_muted));
}

fn muted_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
    );
}
