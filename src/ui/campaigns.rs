//! Campaigns panel (#650): Command Deck compact bars
//! for FW frontlines and sovereignty campaigns. Solar
//! system names resolve offline from the bundled
//! universe (all 8,490 systems, as the intel parser
//! does) so a known system never renders as
//! "Unknown Location" before the ESI name cache fills;
//! faction names come from the fixed FW faction table.
//! Rendered names only — never raw ids.
use super::tokens::TOKENS;
use super::wallet::activity_label;
use super::widgets;
use crate::app::state::AppState;
use crate::campaigns::{faction_name, staleness_label, TELEMETRY_ONLY_BADGE};
use crate::names::resolver::NameResolver;

fn system_name(system_id: i64, resolver: &NameResolver) -> String {
    if let Some(graph) = crate::starmap::UniverseGraph::shared_bundled() {
        if let Some(node) = graph
            .index_of(system_id)
            .and_then(|index| graph.node(index))
        {
            return node.name.clone();
        }
    }
    resolver.location_name(system_id)
}

pub fn show_compact(ui: &mut egui::Ui, state: &AppState, resolver: &NameResolver) {
    widgets::section_title(ui, "Campaigns — Contested Frontlines");
    widgets::badge(ui, TELEMETRY_ONLY_BADGE, TOKENS.warning_bg, TOKENS.warning);
    ui.label(
        egui::RichText::new(
            "Legion Freelance jobs/standings and Fractured Skies progress are not exposed by ESI.",
        )
        .size(TOKENS.typography.small),
    );
    match &state.campaigns.snapshot {
        None => {
            if state.campaigns.last_error.is_some() {
                // First-load failure must say so: an
                // endless "awaiting" would hide a dead
                // endpoint forever (#650 repair).
                widgets::badge(
                    ui,
                    "Campaigns unavailable — last fetch failed",
                    TOKENS.warning_bg,
                    TOKENS.warning,
                );
            }
            ui.label("Awaiting campaign data");
        }
        Some(snap) => {
            let now = state.now_utc().timestamp();
            ui.label(staleness_label(now, snap.fetched_at_unix));
            if state.campaigns.last_error.is_some() {
                widgets::badge(
                    ui,
                    "stale — last fetch failed",
                    TOKENS.warning_bg,
                    TOKENS.warning,
                );
            }
            let contested = snap.top_contested(5);
            for sys in &contested {
                progress_row(
                    ui,
                    &system_name(sys.solar_system_id, resolver),
                    sys.victory_ratio(),
                    &format!(
                        "{:.0}% · {}",
                        sys.victory_ratio() * 100.0,
                        faction_name(sys.occupier_faction_id)
                    ),
                );
            }
            if contested.is_empty() {
                ui.label("No contested systems");
            }
            let sov = snap.top_sov_campaigns(3);
            if !sov.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Sovereignty campaigns")
                        .size(TOKENS.typography.small)
                        .color(TOKENS.text_muted),
                );
                for campaign in sov {
                    let label = campaign
                        .solar_system_id
                        .map(|id| system_name(id, resolver))
                        .unwrap_or_else(|| "Sovereignty campaign".to_string());
                    progress_row(
                        ui,
                        &label,
                        campaign.attacker_score_ratio(),
                        &format!(
                            "{:.0}%{}",
                            campaign.attacker_score_ratio() * 100.0,
                            campaign
                                .event_type
                                .as_deref()
                                .map(|kind| format!(" · {}", activity_label(kind)))
                                .unwrap_or_default()
                        ),
                    );
                }
            }
        }
    }
}

fn progress_row(ui: &mut egui::Ui, name: &str, ratio: f64, detail: &str) {
    let width = ui.available_width();
    let bar = |ui: &mut egui::Ui, width: f32| {
        ui.add(
            egui::ProgressBar::new(ratio as f32)
                .desired_width(width)
                .desired_height(5.0)
                .fill(TOKENS.cyan_telemetry),
        );
    };
    if width >= 330.0 {
        ui.horizontal(|ui| {
            let name_width = width * 0.24;
            ui.allocate_ui_with_layout(
                egui::vec2(name_width, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_width(name_width);
                    ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate())
                        .on_hover_text(name);
                },
            );
            bar(ui, TOKENS.campaigns_bar_width.min(width * 0.25));
            ui.label(widgets::numeric_text(detail));
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(name).strong());
            ui.label(widgets::numeric_text(detail));
        });
        bar(ui, width);
    }
}
