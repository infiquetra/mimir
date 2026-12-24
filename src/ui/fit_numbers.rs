//! What the fit really does in space, on one card: every number from the ship
//! engine with the pilot's skills, implants, modules, charges and drones.

use super::{theme, tokens::TOKENS, widgets};
use crate::{
    dogma::CapState,
    fitting::live::{modes, FitNumbers, SkillBasis},
};
use egui::{Grid, RichText, Ui};

const ABOUT: &str = "Every number follows the game's own published item data: hull, modules, rigs, subsystems, charges, drones, fighters, skills and implants, with stacking penalties. Modules that can cycle are counted as running and nothing is overheated. Saved fits do not record loaded ammunition, so weapons use the strongest matching ammunition in the cargo hold. Cloaks, siege modules, micro jump drives, warp stabilizers and similar modules stay off. Effective hit points assume equal parts of all four damage types. Fleet boosts, combat boosters and effects from other ships are not included.";
const LAYERS: [&str; 3] = ["Shield", "Armor", "Hull"];
const COLUMN_WIDTH: f32 = 240.0;
const COLUMN_GAP: f32 = 20.0;
/// A metric tile with its margins and border.
const TILE_WIDTH: f32 = 212.0;

/// One labelled value. `over` paints a broken budget.
struct Line {
    label: &'static str,
    value: String,
    over: bool,
}

fn line(label: &'static str, value: String) -> Line {
    Line {
        label,
        value,
        over: false,
    }
}

fn amount(label: &'static str, value: f64, unit: &str) -> Line {
    line(label, widgets::format_fitting_amount(value, unit))
}

fn budget(label: &'static str, used: f64, output: f64, unit: &str) -> Line {
    Line {
        label,
        value: format!(
            "{} / {}",
            widgets::format_fitting_amount(used, "").trim_end(),
            widgets::format_fitting_amount(output, unit).trim_end()
        ),
        over: used > output + 1e-6,
    }
}

fn capacitor(state: CapState) -> String {
    match state {
        CapState::Stable(percent) => format!("Stable at {}%", percent.round() as i64),
        CapState::Lasts(seconds) if seconds >= 60.0 => {
            let whole = seconds.round() as i64;
            format!("Lasts {}m {}s", whole / 60, whole % 60)
        }
        CapState::Lasts(seconds) => format!("Lasts {}s", seconds.round() as i64),
    }
}

/// Who flies it and what was assumed, in one short line.
fn basis_line(numbers: &FitNumbers) -> String {
    let skills = match numbers.basis {
        SkillBasis::Pilot => "Your trained skills".to_owned(),
        SkillBasis::AllFive => "All skills at level V (yours are not loaded)".to_owned(),
    };
    let implants = match (numbers.basis, numbers.implants) {
        (SkillBasis::AllFive, None) => String::new(),
        (_, None) => " · Implants not loaded".to_owned(),
        (_, Some(0)) => " · No implants".to_owned(),
        (_, Some(1)) => " · 1 implant".to_owned(),
        (_, Some(n)) => format!(" · {n} implants"),
    };
    let hold = if numbers.from_hold > 0 {
        " · Ammunition from the cargo hold"
    } else {
        ""
    };
    format!("{skills}{implants}{hold}")
}

/// Gaps the pilot can act on. Empty for a clean fit.
fn gap_lines(numbers: &FitNumbers) -> Vec<String> {
    let mut out = Vec::new();
    let mut gap = |count: usize, one: &str, many: &str| match count {
        0 => {}
        1 => out.push(one.to_owned()),
        n => out.push(format!("{n} {many}")),
    };
    gap(
        numbers.unloaded(),
        "1 weapon has no ammunition loaded, so its damage is missing.",
        "weapons have no ammunition loaded, so their damage is missing.",
    );
    gap(
        numbers.wrong_charges,
        "1 charge does not fit its module and is ignored.",
        "charges do not fit their modules and are ignored.",
    );
    gap(
        numbers.unknown,
        "1 item is not in the published game data and is ignored.",
        "items are not in the published game data and are ignored.",
    );
    out
}

fn damage(numbers: &FitNumbers) -> Vec<Line> {
    let ship = &numbers.stats.ship;
    let mut lines = vec![amount("Weapons", ship.dps_weapon, "DPS")];
    if ship.dps_drone > 0.0 || numbers.launched_drones > 0 {
        lines.push(amount("Drones", ship.dps_drone, "DPS"));
    }
    if ship.dps_fighter > 0.0 {
        lines.push(amount("Fighters", ship.dps_fighter, "DPS"));
    }
    lines.push(amount("Volley", ship.volley, "HP"));
    if ship.mining > 0.0 {
        lines.push(amount("Mining", ship.mining, "m³/s"));
    }
    for (layer, value) in LAYERS.into_iter().zip(ship.repair) {
        if value > 0.0 {
            lines.push(amount(layer_repair(layer), value, "HP/s"));
        }
    }
    let sustained: f64 = ship.repair_sustained.iter().sum();
    if ship.repair.iter().sum::<f64>() > sustained + 0.05 {
        lines.push(amount("Repair on capacitor", sustained, "HP/s"));
    }
    lines
}

fn layer_repair(layer: &str) -> &'static str {
    match layer {
        "Shield" => "Shield repair",
        "Armor" => "Armor repair",
        _ => "Hull repair",
    }
}

fn movement(numbers: &FitNumbers) -> Vec<Line> {
    let ship = &numbers.stats.ship;
    vec![
        amount("Speed", ship.velocity, "m/s"),
        amount("Align time", ship.align_secs, "s"),
        amount("Signature", ship.signature, "m"),
        amount("Warp speed", ship.warp_au, "AU/s"),
        amount("Mass", ship.mass, "kg"),
    ]
}

fn targeting(numbers: &FitNumbers) -> Vec<Line> {
    let ship = &numbers.stats.ship;
    let strongest = ship.sensors.iter().copied().fold(0.0, f64::max);
    vec![
        amount("Lock range", ship.lock_range / 1000.0, "km"),
        amount("Scan resolution", ship.scan_resolution, "mm"),
        amount("Sensor strength", strongest, "points"),
        line("Targets", format!("{:.0}", ship.max_targets)),
        amount("Drone range", ship.drone_range / 1000.0, "km"),
    ]
}

fn fitting(numbers: &FitNumbers) -> Vec<Line> {
    let ship = &numbers.stats.ship;
    let mut lines = vec![
        budget("CPU", ship.cpu_used, ship.cpu_output, "tf"),
        budget("Power grid", ship.power_used, ship.power_output, "MW"),
        budget(
            "Calibration",
            ship.calibration_used,
            ship.calibration_output,
            "",
        ),
    ];
    if ship.drone_bay > 0.0 {
        lines.push(budget(
            "Drone bay",
            ship.drone_bay_used,
            ship.drone_bay,
            "m³",
        ));
        lines.push(budget(
            "Drone bandwidth",
            ship.drone_bandwidth_used,
            ship.drone_bandwidth,
            "Mbit/s",
        ));
    }
    if ship.fighter_bay > 0.0 {
        lines.push(budget(
            "Fighter bay",
            ship.fighter_bay_used,
            ship.fighter_bay,
            "m³",
        ));
    }
    lines
}

fn power(numbers: &FitNumbers) -> Vec<Line> {
    let ship = &numbers.stats.ship;
    vec![
        amount("Capacitor", ship.capacitor, "GJ"),
        amount("Module use", ship.capacitor_used, "GJ/s"),
        amount(
            "Peak recharge",
            ship.capacitor_peak + ship.capacitor_added,
            "GJ/s",
        ),
        amount("Shield recharge", ship.shield_peak, "HP/s"),
    ]
}

fn group(ui: &mut Ui, title: &'static str, lines: &[Line]) {
    ui.vertical(|ui| {
        ui.set_width(COLUMN_WIDTH);
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(
            RichText::new(title)
                .size(TOKENS.typography.small)
                .color(theme::TEXT_SECONDARY),
        );
        for row in lines {
            ui.horizontal(|ui| {
                ui.set_width(COLUMN_WIDTH);
                ui.label(row.label);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let text = widgets::numeric_text(&row.value);
                    ui.label(if row.over {
                        text.color(theme::NEGATIVE)
                    } else {
                        text
                    });
                });
            });
        }
    });
}

/// How many cells of `width` fit side by side, at least one.
fn per_row(available: f32, width: f32, gap: f32) -> usize {
    (((available + gap) / (width + gap)).floor() as usize).max(1)
}

/// Groups in as many columns as the pane holds, each under the shortest one.
fn groups(ui: &mut Ui, groups: [(&'static str, Vec<Line>); 5]) {
    let count = per_row(ui.available_width(), COLUMN_WIDTH, COLUMN_GAP).min(groups.len());
    let mut columns: Vec<(usize, Vec<usize>)> = vec![(0, Vec::new()); count];
    for (i, (_, lines)) in groups.iter().enumerate() {
        if let Some(shortest) = columns.iter_mut().min_by_key(|c| c.0) {
            shortest.0 += lines.len() + 2;
            shortest.1.push(i);
        }
    }
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = COLUMN_GAP;
        for (_, members) in columns {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 12.0;
                for i in members {
                    let (title, lines) = &groups[i];
                    group(ui, title, lines);
                }
            });
        }
    });
}

fn headline(ui: &mut Ui, numbers: &FitNumbers) {
    let ship = &numbers.stats.ship;
    let stable = matches!(ship.capacitor_state, CapState::Stable(_));
    let tiles = [
        (
            "Total damage",
            widgets::format_fitting_amount(ship.dps_total(), "DPS"),
            theme::ACCENT_BRASS,
        ),
        (
            "Effective hit points",
            widgets::format_count(ship.ehp_total().round() as i64),
            theme::ACCENT_CYAN,
        ),
        (
            "Speed",
            widgets::format_fitting_amount(ship.velocity, "m/s"),
            theme::TEXT_PRIMARY,
        ),
        (
            "Capacitor",
            capacitor(ship.capacitor_state),
            if stable {
                theme::POSITIVE
            } else {
                theme::WARNING
            },
        ),
    ];
    let gap = ui.spacing().item_spacing.x;
    // Two by two reads better than three and a leftover.
    let across = match per_row(ui.available_width(), TILE_WIDTH, gap) {
        3 => 2,
        n => n,
    };
    for row in tiles.chunks(across) {
        ui.horizontal(|ui| {
            for (label, value, color) in row {
                widgets::metric_tile(ui, label, value, *color);
            }
        });
    }
}

fn layers(ui: &mut Ui, numbers: &FitNumbers, salt: &str) {
    let ship = &numbers.stats.ship;
    Grid::new(("ship_layers", salt))
        .num_columns(7)
        .spacing([18.0, 4.0])
        .show(ui, |ui| {
            for title in [
                "",
                "HP",
                "Effective",
                "EM",
                "Thermal",
                "Kinetic",
                "Explosive",
            ] {
                ui.label(
                    RichText::new(title)
                        .size(TOKENS.typography.small)
                        .color(theme::TEXT_SECONDARY),
                );
            }
            ui.end_row();
            for (i, layer) in LAYERS.into_iter().enumerate() {
                ui.label(layer);
                for whole in [ship.hp[i], ship.ehp[i]] {
                    ui.label(widgets::numeric_text(widgets::format_count(
                        whole.round() as i64
                    )));
                }
                for resonance in ship.resonance[i] {
                    ui.label(widgets::numeric_text(widgets::format_fitting_percent(
                        (1.0 - resonance) * 100.0,
                    )));
                }
                ui.end_row();
            }
        });
}

/// The card. `None` means the hull is not in the published data. `mode` is
/// the tactical mode a hull with modes flies in.
pub fn show(ui: &mut Ui, numbers: Option<&FitNumbers>, mode: &mut usize, salt: &str) {
    widgets::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Ship numbers");
            widgets::provenance_popover(ui, "About these numbers", ABOUT);
            if let Some(numbers) = numbers {
                ui.label(
                    RichText::new(basis_line(numbers))
                        .size(TOKENS.typography.small)
                        .color(theme::TEXT_SECONDARY),
                );
            }
        });
        let Some(numbers) = numbers else {
            ui.label("No numbers for this ship: it is not in the published game data.");
            return;
        };
        if let (Some(at), Some(all)) = (numbers.mode, modes(numbers.hull)) {
            ui.horizontal_wrapped(|ui| {
                ui.label("Mode");
                for (i, (_, name)) in all.into_iter().enumerate() {
                    if ui.selectable_label(i == at, name).clicked() {
                        *mode = i;
                        tracing::debug!("[FITTING] tactical mode set to {name}");
                    }
                }
            });
        }
        headline(ui, numbers);
        for gap in gap_lines(numbers) {
            ui.colored_label(theme::WARNING, gap);
        }
        ui.add_space(TOKENS.spacing_item_y);
        layers(ui, numbers, salt);
        ui.add_space(TOKENS.spacing_item_y);
        groups(
            ui,
            [
                ("Damage and repair", damage(numbers)),
                ("Fitting", fitting(numbers)),
                ("Capacitor and shield", power(numbers)),
                ("Movement", movement(numbers)),
                ("Targeting", targeting(numbers)),
            ],
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_holds_only_what_fits() {
        assert_eq!(per_row(560.0, 250.0, 24.0), 2);
        assert_eq!(per_row(523.0, 250.0, 24.0), 1);
        assert_eq!(per_row(10.0, 250.0, 24.0), 1);
    }

    #[test]
    fn budgets_and_capacitor_read_plainly() {
        assert!(budget("CPU", 101.0, 100.0, "tf").over);
        assert!(!budget("CPU", 100.0, 100.0, "tf").over);
        assert_eq!(capacitor(CapState::Stable(56.4)), "Stable at 56%");
        assert_eq!(capacitor(CapState::Lasts(125.2)), "Lasts 2m 5s");
        assert_eq!(capacitor(CapState::Lasts(41.0)), "Lasts 41s");
    }

    #[test]
    fn the_card_says_whose_skills_and_what_is_missing() {
        let mut numbers = FitNumbers::default();
        assert_eq!(
            basis_line(&numbers),
            "All skills at level V (yours are not loaded)"
        );
        assert!(gap_lines(&numbers).is_empty());
        numbers.basis = SkillBasis::Pilot;
        assert_eq!(
            basis_line(&numbers),
            "Your trained skills · Implants not loaded"
        );
        numbers.implants = Some(2);
        numbers.unknown = 3;
        assert_eq!(basis_line(&numbers), "Your trained skills · 2 implants");
        assert_eq!(
            gap_lines(&numbers),
            ["3 items are not in the published game data and are ignored."]
        );
    }
}
