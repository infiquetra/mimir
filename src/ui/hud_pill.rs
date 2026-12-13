//! Headless-renderable presentation of the two-line tactical HUD.

use crate::hud::model::HudPresentation;
use crate::ui::tokens::TOKENS;

/// The native frame and the headless rendering must signal the same input mode.
pub(crate) fn border(presentation: &HudPresentation) -> egui::Stroke {
    let ink = if presentation.layout_mode {
        TOKENS.brass_sight
    } else {
        TOKENS.stroke_hairline
    };
    egui::Stroke::new(TOKENS.hud_border_width, ink)
}

pub fn show(ui: &mut egui::Ui, presentation: &HudPresentation) -> egui::Response {
    let size = egui::vec2(
        ui.available_width().min(TOKENS.hud_width),
        ui.available_height().min(TOKENS.hud_height),
    );
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect(
        rect,
        TOKENS.hud_radius,
        TOKENS.bg_panel,
        border(presentation),
        egui::StrokeKind::Inside,
    );

    let text_width = (rect.width() - TOKENS.hud_padding_x * 2.0).max(0.0);
    let row_height = TOKENS.hud_row_height.min(rect.height() / 2.0);
    let text_left = rect.left() + TOKENS.hud_padding_x.min(rect.width() / 2.0);
    let first_row = rect.center().y - row_height;
    let title = egui::RichText::new(&presentation.title)
        .font(TOKENS.typography.body_font())
        .color(presentation.accent);
    let detail = egui::RichText::new(&presentation.detail)
        .font(TOKENS.typography.mono_font())
        .color(TOKENS.text_muted);
    for (text, top) in [(title, first_row), (detail, rect.center().y)] {
        let row = egui::Rect::from_min_size(
            egui::pos2(text_left, top),
            egui::vec2(text_width, row_height),
        );
        let mut row_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(row)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        row_ui.set_clip_rect(row.intersect(ui.clip_rect()));
        row_ui.add(egui::Label::new(text).truncate());
    }
    response
}
