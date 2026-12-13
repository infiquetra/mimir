//! Deterministic demo presentation and palette shared with the native strip.

use chrono::{DateTime, Utc};

use crate::multibox::dock_strip::{DockStrip, PilotAlert};
use crate::multibox::TccStatus;

use super::tokens::TOKENS;

pub const PREVIEW_BAR_COUNT: usize = 7;

pub fn preview_color(index: usize) -> egui::Color32 {
    [
        TOKENS.cyan_telemetry,
        TOKENS.brass_sight,
        TOKENS.dmg_kinetic,
        TOKENS.positive,
        TOKENS.sec_wh,
        TOKENS.dmg_thermal,
        TOKENS.warning,
    ][index % PREVIEW_BAR_COUNT]
}

pub fn alert_color(alert: PilotAlert) -> egui::Color32 {
    match alert {
        PilotAlert::Combat => TOKENS.warning,
        PilotAlert::Tackle => TOKENS.danger,
    }
}

pub fn show_demo(ui: &mut egui::Ui, strip: &DockStrip, now: DateTime<Utc>) {
    if strip.status != TccStatus::Demo {
        return;
    }
    let available = ui.available_width();
    let tile_width = (strip.width as f32).min(available);
    let spacing = ui.spacing().item_spacing.x;
    let columns = (((available + spacing) / (tile_width + spacing)) as usize).max(1);
    let inset = 8;
    let content_width = (tile_width - f32::from(inset) * 2.0 - 2.0).max(1.0);
    let tiles: Vec<_> = strip
        .pilots()
        .iter()
        .enumerate()
        .filter(|(_, pilot)| strip.pilot_settings(&pilot.name).enabled)
        .collect();
    for row in tiles.chunks(columns) {
        ui.horizontal_top(|ui| {
            for &(slot, pilot) in row {
                let edge = strip
                    .alert_for(&pilot.name, now)
                    .map(alert_color)
                    .unwrap_or(TOKENS.stroke_strong);
                egui::Frame::new()
                    .fill(TOKENS.bg_deck)
                    .stroke(egui::Stroke::new(1.0, edge))
                    .corner_radius(TOKENS.radius_control)
                    .inner_margin(egui::Margin::same(inset))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(content_width);
                            ui.label(
                                egui::RichText::new(&pilot.name)
                                    .font(TOKENS.typography.small_font())
                                    .color(TOKENS.text_primary),
                            );
                            show_preview_bars(ui, content_width, slot);
                        });
                    });
            }
        });
    }
}

fn show_preview_bars(ui: &mut egui::Ui, width: f32, slot: usize) {
    let (bars, _) = ui.allocate_exact_size(egui::vec2(width, width * 0.26), egui::Sense::hover());
    let column_width = bars.width() / PREVIEW_BAR_COUNT as f32;
    for column in 0..PREVIEW_BAR_COUNT {
        let fraction = 0.30 + 0.10 * ((slot * 3 + column * 5) % PREVIEW_BAR_COUNT) as f32;
        let height = bars.height() * fraction;
        let bar = egui::Rect::from_min_size(
            egui::pos2(
                bars.left() + column as f32 * column_width,
                bars.bottom() - height,
            ),
            egui::vec2(column_width * 0.76, height),
        );
        ui.painter().rect_filled(bar, 0, preview_color(column));
    }
}
