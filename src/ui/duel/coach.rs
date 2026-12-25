//! Flying advice: whether to take the fight, and how to fly it.
use super::{widgets, Ui, TOKENS};
use crate::{
    app::duel::{Duel, Lesson},
    fitting::dogfight::advice::{Advice, Call},
    names::{resolver::is_displayable_name, FittingTypes},
};
use egui::vec2;

pub(super) fn show(ui: &mut Ui, duel: &Duel, types: &FittingTypes) {
    let coach = &duel.coach;
    if coach.working() {
        ui.separator();
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Practicing this fight…");
        });
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
        return;
    }
    match &coach.lesson {
        None => {}
        Some(Lesson::Unavailable(why)) => {
            ui.separator();
            ui.colored_label(TOKENS.text_muted, *why);
        }
        Some(Lesson::Ready {
            advice,
            tested,
            notes,
        }) => {
            ui.separator();
            lesson(ui, advice, *tested, notes, types);
            ui.separator();
            // The chart below holds one range, so it may well disagree.
            widgets::section_title(ui, "If both hold this range and speed");
        }
    }
}

fn lesson(
    ui: &mut Ui,
    advice: &Advice,
    tested: bool,
    notes: &[&'static str],
    types: &FittingTypes,
) {
    let call = advice.odds.call();
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, advice.headline());
        let badge = if tested {
            "Estimate"
        } else {
            "Not tested for these fits"
        };
        widgets::badge(ui, badge, TOKENS.warning_bg, TOKENS.warning);
    });
    let color = match call {
        Call::Fight => TOKENS.positive,
        Call::Even => TOKENS.brass_sight,
        Call::Leave => TOKENS.negative,
    };
    ui.colored_label(color, advice.odds.sentence());
    if call == Call::Leave {
        ui.colored_label(TOKENS.brass_sight, "If you are caught");
    }
    ui.push_id("steps", |ui| {
        egui::Grid::new("table")
            .num_columns(2)
            .spacing(vec2(16., 4.))
            .show(ui, |ui| {
                for (what, how) in &advice.steps {
                    ui.colored_label(TOKENS.text_muted, *what);
                    ui.label(how);
                    ui.end_row();
                }
                let loads = loads(advice, types);
                if !loads.is_empty() {
                    ui.colored_label(TOKENS.text_muted, "Ammunition");
                    ui.label(loads);
                    ui.end_row();
                }
            });
    });
    ui.collapsing("How this was worked out", |ui| {
        ui.label(format!(
            "The chance combines {} practice fights with each side's hit points times damage.",
            advice.fights
        ));
        ui.label("Tested once on 800 public one-against-one kills it had not seen: it named 79% of the winners, and in groups of 100 what happened was within about five points of what it said.");
        ui.label("Those were frigates to battleships with a drive and a warp scrambler or disruptor. Kill records show neither escapes nor the starting distance.");
        ui.label("Not modeled: overheating, jamming, boosters and fleet links, drones being shot, bumping, flying in three dimensions, other ships joining, pilot mistakes.");
        ui.label("Best start and how to fly come from practice alone. Scenario edits below do not change this advice.");
        for note in notes {
            ui.label(*note);
        }
    });
}

fn loads(advice: &Advice, types: &FittingTypes) -> String {
    let km = |m: f64| format!("{:.1}", m / 1000.);
    advice
        .loads
        .iter()
        .filter_map(|l| {
            let name = types
                .lookup_by_id(l.charge)
                .map(|r| r.name.as_str())
                .filter(|n| is_displayable_name(n))?;
            Some(format!("{name} at {} to {} km", km(l.from_m), km(l.to_m)))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}
