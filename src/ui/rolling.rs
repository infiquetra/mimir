//! Session-only rolling estimates for the selected chain edge.

use super::{tokens::TOKENS, widgets::format_count};
use crate::exploration::rolling::{Draft, Estimate, MAX_KG};

fn parse_kg(text: &str) -> Option<f64> {
    let text = text.trim();
    let kg = text.replace(',', "").parse::<u64>().ok()?;
    if kg > MAX_KG || (text.contains(',') && text != format_count(kg as i64)) {
        return None;
    }
    Some(kg as f64)
}

#[test]
fn shared_chain_overlay_rolling_editor_requires_whole_kilograms() {
    assert_eq!(parse_kg("1,200,000"), Some(1_200_000.0));
    assert_eq!(parse_kg(" 1200000 "), Some(1_200_000.0));
    for input in ["1,25", "0.5", "-1", "NaN", "9007199254740992"] {
        assert_eq!(parse_kg(input), None);
    }
}

fn mass_input(ui: &mut egui::Ui, label: egui::Id, kg: &mut u64, speed: f64) -> bool {
    let editor = egui::DragValue::new(kg)
        .range(0..=MAX_KG)
        .speed(speed)
        .update_while_editing(false)
        .custom_formatter(|v, _| format_count(v as i64))
        .custom_parser(parse_kg)
        .suffix(" kg");
    let response = ui.add(editor).labelled_by(label);
    if response.changed() {
        tracing::debug!("[EXPLORE] edited rolling mass estimate");
    }
    response.has_focus()
}

fn band([low, high]: [u64; 2]) -> egui::RichText {
    let text = if low == high {
        format_count(low as i64)
    } else {
        format!("{}–{}", format_count(low as i64), format_count(high as i64))
    };
    egui::RichText::new(text).font(TOKENS.typography.mono_font())
}

/// Returns whether a mass editor has keyboard focus. Scope the UI to the edge.
pub fn show(ui: &mut egui::Ui, draft: &mut Draft) -> bool {
    let mut focused = false;
    ui.horizontal_wrapped(|ui| {
        for (label, known, manual) in [
            ("Nominal total", draft.total_kg, &mut draft.manual_total_kg),
            ("Jump limit", draft.jump_kg, &mut draft.manual_jump_kg),
        ] {
            let caption = ui.colored_label(TOKENS.text_muted, label);
            if let Some(kg) = known {
                ui.monospace(format!("{} kg", format_count(kg as i64)));
            } else {
                ui.colored_label(TOKENS.warning, "Manual");
                focused |= mass_input(ui, caption.id, manual, 1_000_000.0);
            }
        }
        let used = ui.colored_label(TOKENS.text_muted, "Used mass");
        focused |= mass_input(ui, used.id, &mut draft.used_kg, 1_000_000.0);
    });

    ui.horizontal_wrapped(|ui| {
        if let Some(remaining) = draft.remaining_kg() {
            ui.colored_label(TOKENS.brass_sight, "Remaining kg · ±10%");
            ui.colored_label(TOKENS.cyan_telemetry, band(remaining));
            if remaining[0] == 0 {
                ui.colored_label(
                    TOKENS.warning,
                    if remaining[1] == 0 {
                        "Budget exhausted"
                    } else {
                        "Collapse possible"
                    },
                );
            }
        }
        if draft.remaining_kg().is_none() || draft.jump_kg.unwrap_or(draft.manual_jump_kg) == 0 {
            ui.colored_label(
                TOKENS.warning,
                "Unknown limits · enter missing values to estimate",
            );
        }
        ui.colored_label(
            TOKENS.text_muted,
            "One-way estimates · excludes regeneration and unlogged traffic",
        );
    });

    egui::ScrollArea::horizontal()
        .id_salt("rolling_passes")
        .show(ui, |ui| {
            focused |= pass_table(ui, draft);
        });
    focused
}

fn pass_table(ui: &mut egui::Ui, draft: &mut Draft) -> bool {
    let mut added = None;
    let mut focused = false;
    egui::Grid::new("rolling_estimates")
        .min_row_height(28.0)
        .show(ui, |ui| {
            ui.colored_label(TOKENS.text_muted, "Pass");
            ui.colored_label(TOKENS.text_muted, "Fitted mass")
                .on_hover_text("Replace example masses with the values for your fit.");
            ui.colored_label(TOKENS.text_muted, "Before shrink")
                .on_hover_text("Counts exclude the pass that reaches half the original mass.");
            ui.colored_label(TOKENS.text_muted, "Before collapse")
                .on_hover_text("Counts exclude the pass that exhausts the remaining mass.");
            ui.colored_label(TOKENS.text_muted, "Log pass");
            ui.end_row();

            let battleship =
                "Higgs Anchor doubles the hull and the drive's 50 million kg addition.";
            let cruiser =
                "Heavy interdiction cruiser with four Zero-Point Mass Entanglers active. \
                Propulsion off. Estimate rounded up to a tonne.";
            for (index, (label, hint, action)) in [
                ("Cold", battleship, "Add cold"),
                ("100MN / 500MN Prop-Hot", battleship, "Add hot"),
                ("HIC Devoter Zero-Mass", cruiser, "Add Devoter"),
                ("HIC Onyx Zero-Mass", cruiser, "Add Onyx"),
            ]
            .into_iter()
            .enumerate()
            {
                let caption = ui.label(label).on_hover_text(hint);
                let kg = &mut draft.passes_kg[index];
                let speed = if index < 2 { 1_000_000.0 } else { 1_000.0 };
                focused |= mass_input(ui, caption.id, kg, speed);
                let pass = *kg;
                match draft.estimate(pass) {
                    Estimate::Passes { shrink, collapse } => {
                        ui.label(band(shrink));
                        let ink = if collapse[0] == 0 {
                            TOKENS.warning
                        } else {
                            TOKENS.cyan_telemetry
                        };
                        ui.colored_label(ink, band(collapse));
                    }
                    reason => {
                        let label = if reason == Estimate::OverLimit {
                            "Over limit"
                        } else {
                            "Unknown"
                        };
                        ui.colored_label(TOKENS.warning, label);
                        ui.colored_label(TOKENS.warning, label);
                    }
                }
                if ui
                    .add_enabled(draft.can_add(pass), egui::Button::new(action))
                    .on_hover_text("Add one crossing to the used mass on this connection")
                    .clicked()
                {
                    added = Some(pass);
                }
                ui.end_row();
            }
        });
    if let Some(pass) = added {
        draft.add_pass(pass);
        ui.ctx().request_repaint();
    }
    focused
}
