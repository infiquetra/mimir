//! Live Intel view (#647): decaying per-system threat
//! scores fused from local intel chat (parsed in memory
//! by the shell; raw lines and pilot names never reach
//! state) and rate-limited public system-kills lookups.
//! The threat-pulse legend matches the Star Map rings;
//! the feed renders derived records only — resolved
//! system and hull names, counts, and ages from
//! `state.now_utc()`. Visual pulses only: this view has
//! no audio side effects at all.

use super::tokens::TOKENS;
use super::widgets;
use crate::app::state::AppState;
use crate::starmap::intel_fusion::{threat_band, FeedEntry, IntelSource};

const THREAT_HELP: &str = "Critical (75%+), Elevated (45%+), Watch (20%+), Fading, Clear. \
    Pulses fade over 30 minutes (about 63% strength at 5m, 25% at 15m). \
    A clear report resets its system at once. Intel chat stays on this machine.";
const FILTER_HELP: &str = "The channel filter narrows this feed only. \
    Star Map pulses and routing use every fused channel.";

/// Band colors from the token palette (legend + feed).
fn band_color(score: f32) -> egui::Color32 {
    if score >= 0.75 {
        TOKENS.negative
    } else if score >= 0.45 {
        TOKENS.warning
    } else if score >= 0.20 {
        TOKENS.brass_sight
    } else if score > 0.0 {
        TOKENS.text_muted
    } else {
        TOKENS.positive
    }
}

/// Relative age for one record (`just now`, `4m ago`).
fn age_label(now_unix: i64, at_unix: i64) -> String {
    let age = now_unix - at_unix;
    if age < 60 {
        "just now".to_string()
    } else if age < 3600 {
        format!("{}m ago", age / 60)
    } else {
        format!("{}h {}m ago", age / 3600, (age % 3600) / 60)
    }
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState) {
    ui.heading("Intel");
    if !state.demo {
        ui.horizontal_wrapped(|ui| {
            let paste = ui.button("Compare Local pilots");
            if paste.clicked() {
                paste.request_focus();
            }
            if paste.has_focus() {
                state.text_input_focused = true;
                ui.label("Paste a pilot list here with Ctrl/Cmd+V.");
                // Consume only a paste directed to this focused control. No
                // background reads or raw-name drafts in the Intel feed.
                let pasted = ui.input_mut(|input| {
                    let index = input
                        .events
                        .iter()
                        .position(|e| matches!(e, egui::Event::Paste(_)))?;
                    Some(input.events.remove(index))
                });
                if let Some(egui::Event::Paste(text)) = pasted {
                    state.paste_local(&text);
                    paste.surrender_focus();
                }
            }
        });
    }
    let now_unix = state.now_utc().timestamp();
    let feed = state.intel.feed(now_unix);
    let threats = state.intel.threat_map(now_unix);
    if !threats.is_empty() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(5));
    }

    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            widgets::section_title(ui, "Threat pulses");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                widgets::provenance_popover(ui, "Threat pulses", THREAT_HELP);
            });
        });
        ui.horizontal_wrapped(|ui| {
            let (surface, ink) = if threats.is_empty() {
                (TOKENS.positive_bg, TOKENS.positive)
            } else {
                (TOKENS.warning_bg, TOKENS.warning)
            };
            widgets::badge(ui, &format!("{} active", threats.len()), surface, ink);
            ui.label(format!("{} systems tracked", feed.len()));
        });
        let mut avoid = state.intel.avoid_threatened;
        if ui
            .checkbox(&mut avoid, "Avoid threatened systems when routing")
            .changed()
        {
            tracing::info!("[INTEL] avoid threatened systems toggled enabled={avoid}");
            state.intel.avoid_threatened = avoid;
        }
        if !state.demo && !state.intel.kills_status.is_empty() {
            ui.label(
                egui::RichText::new(state.intel.kills_status.as_str())
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
        }
    });

    // Filtering this list never changes the map's routing inputs.
    let channels = state.intel.channels();
    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            widgets::section_title(ui, "Live intel feed");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut description = FILTER_HELP.to_owned();
                if state.demo && !state.intel.kills_status.is_empty() {
                    description.push(' ');
                    description.push_str(&state.intel.kills_status);
                }
                widgets::provenance_popover(ui, "Live intel feed", &description);
            });
        });
        if !channels.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let all_selected = state.intel_channel_filter.is_none();
                if ui.selectable_label(all_selected, "All channels").clicked() {
                    tracing::debug!(systems = feed.len(), "[INTEL] showing all feed channels");
                    state.intel_channel_filter = None;
                }
                for channel in &channels {
                    let selected = state.intel_channel_filter.as_deref() == Some(channel.as_str());
                    if ui.selectable_label(selected, channel).clicked() {
                        tracing::debug!("[INTEL] channel filter set");
                        state.intel_channel_filter = if selected {
                            None
                        } else {
                            Some(channel.clone())
                        };
                    }
                }
            });
        }

        let shown: Vec<&FeedEntry> = feed
            .iter()
            .filter(|entry| match &state.intel_channel_filter {
                None => true,
                Some(channel) => entry.report.channel.as_deref() == Some(channel.as_str()),
            })
            .collect();
        if shown.is_empty() {
            ui.label(
                "No intel yet. In live mode, EVE intel chat lines are parsed on this \
                 machine as they land (Settings > Local telemetry).",
            );
        }
        egui::ScrollArea::vertical()
            .id_salt("intel_feed_scroll")
            .max_height(ui.clip_rect().height() * 0.44)
            .show(ui, |ui| {
                for entry in shown {
                    ui.separator();
                    feed_row(ui, entry, now_unix);
                }
            });
    });
    widgets::card(ui, |ui| campaign_pulse(ui, state, now_unix));
}

fn campaign_pulse(ui: &mut egui::Ui, state: &AppState, now_unix: i64) {
    widgets::section_title(ui, "Campaign pulse");
    let Some(snapshot) = &state.campaigns.snapshot else {
        ui.label(if state.campaigns.last_error.is_some() {
            "Campaign data unavailable"
        } else {
            "Awaiting campaign data"
        });
        return;
    };
    let graph = crate::starmap::UniverseGraph::shared_bundled();
    let frontlines = snapshot.top_contested(3);
    if frontlines.is_empty() {
        ui.label("No contested systems");
    }
    for system in frontlines {
        let name = graph
            .as_ref()
            .and_then(|g| g.index_of(system.solar_system_id).and_then(|i| g.node(i)))
            .map_or("Unknown Location", |node| node.name.as_str());
        let ratio = system.victory_ratio();
        ui.horizontal(|ui| {
            ui.strong(name);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    widgets::numeric_text(format!("{:.0}% contested", ratio * 100.0))
                        .color(TOKENS.brass_sight),
                );
            });
        });
        ui.add(
            egui::ProgressBar::new(ratio as f32)
                .desired_width(ui.available_width())
                .desired_height(TOKENS.strip_connector_width)
                .fill(TOKENS.brass_sight),
        )
        .on_hover_text(crate::campaigns::faction_name(system.occupier_faction_id));
    }
    let count = snapshot.sov_campaigns.len();
    ui.label(format!(
        "{count} sovereignty {}",
        if count == 1 { "campaign" } else { "campaigns" }
    ));
    let status = if state.campaigns.last_error.is_some() {
        "Last refresh failed".to_owned()
    } else {
        crate::campaigns::staleness_label(now_unix, snapshot.fetched_at_unix)
    };
    ui.label(
        egui::RichText::new(status)
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
    );
}

fn feed_row(ui: &mut egui::Ui, entry: &FeedEntry, now_unix: i64) {
    let report = &entry.report;
    ui.horizontal(|ui| {
        // Lay the pill against the right edge before allocating the remaining name width.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            widgets::badge(
                ui,
                &format!(
                    "{} {}%",
                    threat_band(entry.score),
                    (entry.score * 100.0) as i64
                ),
                TOKENS.bg_card_elevated,
                band_color(entry.score),
            );
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(egui::RichText::new(&report.system_name).strong()).truncate(),
                )
                .on_hover_text(&report.system_name);
            });
        });
    });
    ui.horizontal_wrapped(|ui| {
        ui.label(
            widgets::numeric_text(age_label(now_unix, report.at_unix)).color(TOKENS.text_muted),
        );
        for badge in report.badges() {
            let (background, foreground) = if badge == "Clear" {
                (TOKENS.positive_bg, TOKENS.positive)
            } else {
                (TOKENS.warning_bg, TOKENS.warning)
            };
            widgets::badge(ui, badge, background, foreground);
        }
    });
    let mut detail: Vec<String> = Vec::new();
    if !report.ships.is_empty() {
        detail.push(report.ships.join(" + "));
    }
    if let Some(gate) = &report.gate_system_name {
        detail.push(format!("{gate} gate"));
    }
    if let Some(count) = report.hostile_count {
        detail.push(if report.source == IntelSource::SystemKills {
            format!("{count} ship kills")
        } else {
            format!("{count} reported")
        });
    }
    if let Some(channel) = &report.channel {
        detail.push(format!("via {channel}"));
    }
    if !detail.is_empty() {
        ui.label(
            egui::RichText::new(detail.join(" · "))
                .font(TOKENS.typography.small_font())
                .color(TOKENS.text_muted),
        );
    }
}
