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
    let now_unix = state.now_utc().timestamp();
    let feed = state.intel.feed(now_unix);
    let threats = state.intel.threat_map(now_unix);
    ui.label(
        egui::RichText::new(format!(
            "{} tracked system(s) · {} with live threat · chat stays on this machine",
            feed.len(),
            threats.len()
        ))
        .font(TOKENS.typography.small_font())
        .color(TOKENS.text_muted),
    );
    if !threats.is_empty() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(5));
    }

    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Threat pulses");
        ui.horizontal_wrapped(|ui| {
            for (score, label) in [
                (0.9_f32, "Critical (75%+)"),
                (0.6, "Elevated (45%+)"),
                (0.3, "Watch (20%+)"),
                (0.05, "Fading"),
                (0.0, "Clear"),
            ] {
                widgets::badge(ui, label, TOKENS.bg_card_elevated, band_color(score));
            }
        });
        ui.label(
            egui::RichText::new(
                "Pulses fade over 30 minutes (about 63% strength at 5m, 25% at 15m). \
                 A clear report resets its system at once.",
            )
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
        );
        let mut avoid = state.intel.avoid_threatened;
        if ui
            .checkbox(&mut avoid, "Avoid threatened systems when routing")
            .changed()
        {
            tracing::info!("[INTEL] avoid threatened systems toggled enabled={avoid}");
            state.intel.avoid_threatened = avoid;
        }
        if !state.intel.kills_status.is_empty() {
            ui.label(
                egui::RichText::new(state.intel.kills_status.as_str())
                    .font(TOKENS.typography.small_font())
                    .color(TOKENS.text_muted),
            );
        }
    });

    // --- Channel filters ---
    let channels = state.intel.channels();
    if !channels.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label("Channel:");
            let all_selected = state.intel_channel_filter.is_none();
            if ui.selectable_label(all_selected, "All channels").clicked() {
                tracing::debug!("[INTEL] channel filter cleared");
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
        ui.label(
            egui::RichText::new(
                "Filter narrows this feed only; Star Map pulses and routing use every fused channel.",
            )
            .font(TOKENS.typography.small_font())
            .color(TOKENS.text_muted),
        );
    }

    // --- Live feed (derived records only) ---
    widgets::card(ui, |ui| {
        widgets::section_title(ui, "Live intel feed");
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
            .show(ui, |ui| {
                for entry in shown {
                    feed_row(ui, entry, now_unix);
                }
            });
    });
}

fn feed_row(ui: &mut egui::Ui, entry: &FeedEntry, now_unix: i64) {
    let report = &entry.report;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new(report.system_name.as_str())
                .font(TOKENS.typography.body_font())
                .color(TOKENS.text_primary),
        );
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
        for badge in report.badges() {
            let (background, foreground) = if badge == "Clear" {
                (TOKENS.positive_bg, TOKENS.positive)
            } else {
                (TOKENS.warning_bg, TOKENS.warning)
            };
            widgets::badge(ui, badge, background, foreground);
        }
        ui.label(
            egui::RichText::new(age_label(now_unix, report.at_unix))
                .font(TOKENS.typography.mono_font())
                .color(TOKENS.text_muted),
        );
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
