//! Campaigns panel (#650): Command Deck compact bars. Resolved names only.
use super::tokens::TOKENS;
use super::widgets;
use crate::app::state::AppState;
use crate::campaigns::{staleness_label, TELEMETRY_ONLY_BADGE};
use crate::names::resolver::NameResolver;

pub fn show_compact(ui: &mut egui::Ui, state: &AppState, resolver: &NameResolver) {
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Campaigns — Contested Frontlines");
        widgets::badge(ui, TELEMETRY_ONLY_BADGE, TOKENS.warning_bg, TOKENS.warning);
        ui.label(egui::RichText::new("Legion Freelance jobs/standings and Fractured Skies progress are not exposed by ESI.").size(TOKENS.typography.small));
        match &state.campaigns.snapshot {
            None => {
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
                for sys in snap.top_contested(5) {
                    ui.horizontal(|ui| {
                        ui.label(resolver.location_name(sys.solar_system_id));
                        ui.add(
                            egui::ProgressBar::new(sys.victory_ratio() as f32)
                                .desired_width(TOKENS.campaigns_bar_width),
                        );
                        ui.label(format!("{:.0}%", sys.victory_ratio() * 100.0));
                    });
                }
                if snap.top_contested(5).is_empty() {
                    ui.label("No contested systems");
                }
            }
        }
    });
}
