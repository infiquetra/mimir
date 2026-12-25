//! Both entry points inspect a frozen, local projection. Nothing in this
//! module dispatches a shell action, reads the clipboard or saves a fitting.
mod coach;
mod plots;

use super::{fittings::fitting_display_name, tokens::TOKENS, widgets};
use crate::{
    app::{
        duel::{medium_neut, Duel, Profile},
        state::AppState,
    },
    demo::data::DEMO_OPPONENT_FITTING_IDS,
    esi::models::CharacterFitting,
    fitting::{
        duel_sim::{Hull, Injector, Neut, Repair, MAX_THREATS},
        parse_import,
        variants::Variant,
        EftImportOutcome, ImportedFitting, MAX_EFT_IMPORT_BYTES, SCARAB_POD_M, SCARAB_POD_S,
    },
    names::FittingTypes,
};
use egui::{Button, Slider, Ui};

fn snapshot(
    state: &AppState,
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    types: &FittingTypes,
) -> Duel {
    let implants = state
        .character_details
        .as_ready()
        .and_then(|d| d.implants.as_deref().ok());
    let project = |skills| Profile::fit(fit, draft, variant, skills, implants, types);
    Duel {
        all_five: project(None),
        active: state
            .skills
            .as_ready()
            .and_then(|s| project(Some(&s.skills))),
        ..Default::default()
    }
}

pub(super) fn launch(
    state: &mut AppState,
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    variant: Option<&Variant>,
    types: Option<&FittingTypes>,
) {
    tracing::debug!("[FITTING] opening tactical duel");
    let mut duel = types
        .map(|t| snapshot(state, fit, draft, variant, t))
        .unwrap_or_default();
    // Flying advice needs a real opponent, so the demo brings one.
    let sparring = saved(state)
        .iter()
        .find(|f| state.demo && DEMO_OPPONENT_FITTING_IDS.contains(&f.fitting_id));
    if let Some(opponent) =
        sparring.and_then(|f| types.and_then(|t| Profile::fit(f, None, None, None, None, t)))
    {
        duel.threats = vec![opponent];
    }
    state.duel = Some(duel);
}

fn saved(state: &AppState) -> &[CharacterFitting] {
    state
        .fittings
        .as_ready()
        .and_then(|s| s.fittings.as_ref().ok())
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(super) fn replay(
    ui: &mut Ui,
    state: &mut AppState,
    baseline: Option<&CharacterFitting>,
    range: Option<f64>,
    types: Option<&FittingTypes>,
) {
    let mut duel = state.duel_replay.take().unwrap_or_else(|| {
        tracing::debug!("[AAR] opening offline what-if replay");
        let fits = saved(state);
        let source = baseline
            .or_else(|| {
                fits.iter()
                    .find(|f| Some(f.fitting_id) == state.fittings_selected_fitting_id)
            })
            .or_else(|| fits.first());
        let mut duel = match (source, types) {
            (Some(f), Some(t)) => snapshot(state, f, None, None, t),
            _ => Duel::default(),
        };
        if let Some(km) = range {
            duel.orbit.distance_m = (km * 1000.).clamp(500., 150_000.);
        }
        duel.scrub = state.combat_aar.scrub_seconds.clamp(0., 300.).round() as u16;
        duel
    });
    ui.horizontal_wrapped(|ui| {
        let origin = if baseline.is_some() {
            "Comparison baseline"
        } else {
            "Saved fit"
        };
        ui.label(format!(
            "{origin} · Encounter at {:.0} s",
            state.combat_aar.scrub_seconds
        ));
        ui.colored_label(
            TOKENS.text_muted,
            range.map_or_else(
                || "Range unrecorded · Set an estimate".into(),
                |k| format!("Recorded range {k:.1} km"),
            ),
        );
        ui.label("Hypothetical opponents · Start at full strength");
    });
    show(ui, state, &mut duel, types);
    state.duel_replay = Some(duel);
}

pub(super) fn show(
    ui: &mut Ui,
    state: &mut AppState,
    duel: &mut Duel,
    types: Option<&FittingTypes>,
) {
    let Some(types) = types else {
        ui.label("Duel unavailable · Fitting rules missing");
        return;
    };
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, "Tactical duel");
        if let Some(p) = duel.pilot() {
            ui.colored_label(TOKENS.cyan_telemetry, &p.name);
        }
        ui.selectable_value(&mut duel.use_active, false, "All V");
        ui.add_enabled_ui(duel.active.is_some(), |ui| {
            ui.selectable_value(&mut duel.use_active, true, "Active Pilot");
        });
        if duel.active.is_none() {
            ui.label("Pilot skills unavailable");
        }
        ui.separator();
        let n = duel.threats.len();
        ui.label(if n == 1 {
            "1 opposing hull".to_owned()
        } else {
            format!("{n} opposing hulls")
        });
        widgets::badge(ui, "Projection only", TOKENS.warning_bg, TOKENS.warning);
    });
    duel.study();
    coach::show(ui, duel, types);
    let mut range = duel.orbit.distance_m / 1000.;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add(
                Slider::new(&mut range, 0.5..=150.)
                    .step_by(0.1)
                    .text("Range (km)"),
            )
            .changed()
        {
            duel.orbit.distance_m = range * 1000.;
        }
        ui.add(
            Slider::new(&mut duel.orbit.transversal_ms, 0.0..=5000.)
                .integer()
                .text("Transversal (m/s)"),
        );
        ui.selectable_value(&mut duel.orbit.pilot_orbits, true, "Pilot orbits");
        ui.selectable_value(&mut duel.orbit.pilot_orbits, false, "Targets orbit");
        ui.checkbox(&mut duel.orbit.microwarpdrive, "Microwarpdrive");
    });
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(TOKENS.text_muted, "Incoming");
        let mut remove = None;
        for (i, profile) in duel.threats.iter().enumerate() {
            ui.push_id(i, |ui| {
                ui.colored_label(TOKENS.negative, &profile.name);
                if duel.threats.len() > 1 && ui.small_button(format!("Remove {}", i + 1)).clicked()
                {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            duel.threats.remove(i);
        }
        if ui
            .add_enabled(duel.threats.len() < MAX_THREATS, Button::new("Add brawler"))
            .clicked()
        {
            duel.threats.push(Profile::preset());
            tracing::debug!("[UI] duel threat added");
        }
    });
    ui.collapsing("Choose fits or paste an opponent", |ui| {
        choose(ui, state, duel, types);
    });
    ui.collapsing("Pressure, charges and repair cycles", |ui| {
        ui.label("Scenario edits affect only the displayed skill profile and opposing stack.");
        let pilot = if duel.use_active {
            &mut duel.active
        } else {
            &mut duel.all_five
        };
        if let Some(profile) = pilot {
            ui.push_id("pilot", |ui| configure(ui, "Pilot", &mut profile.ship));
        }
        for (i, enemy) in duel.threats.iter_mut().enumerate() {
            ui.push_id(("threat", i), |ui| {
                configure(ui, &format!("Opponent {}", i + 1), &mut enemy.ship)
            });
        }
    });
    if let Some(error) = duel.error {
        ui.colored_label(TOKENS.warning, error);
    }
    if duel
        .threats
        .iter()
        .any(|t| t.ship.weapons.is_empty() && t.ship.pod.is_none())
    {
        ui.colored_label(
            TOKENS.warning,
            "Some opponents have no modeled damage · Check loaded charges",
        );
    }
    if let Some(pilot) = duel.pilot() {
        if pilot.ship.weapons.is_empty() && pilot.ship.pod.is_none() {
            ui.colored_label(
                TOKENS.warning,
                "No modeled pilot damage · Load charges or set a scenario weapon",
            );
        }
    }
    match duel.update() {
        Ok(pending) => {
            if pending {
                ui.ctx().request_repaint();
            }
            if let Some(chart) = &duel.cache {
                plots::show(ui, chart, &mut duel.scrub, &mut duel.orbit.distance_m);
            }
        }
        Err(reason) => {
            ui.colored_label(TOKENS.warning, reason);
        }
    }
    ui.colored_label(TOKENS.warning, "Opponent skills, implants and charges unverified · Jamming, tracking disruption, damping and target painting unmodeled");
    ui.collapsing("Model assumptions and exclusions", |ui| {
        ui.label("Fixed range · Focus fire in listed order · Stop at first side lost");
        ui.label("One moving side · Strongest web · Scram removes a fivefold microwarpdrive boost");
        ui.label("Charges replenish after each reload. Timers round up to whole seconds.");
        ui.label("Boosters inject when a full charge fits or the capacitor is empty.");
        ui.label("Neutralizers pulse before repairs. Powered weapons share one capacitor budget.");
        for profile in duel.pilot().into_iter().chain(&duel.threats) {
            ui.colored_label(TOKENS.brass_sight, &profile.name);
            for &note in &profile.notes {
                ui.label(note);
            }
        }
    });
}

fn choose(ui: &mut Ui, state: &mut AppState, duel: &mut Duel, types: &FittingTypes) {
    ui.label("Imported opponents use All V. Replace the stack or add one hull.");
    ui.label("Flying advice appears for a single real opponent.");
    let mut pick = None;
    for f in saved(state)
        .iter()
        .take(super::fittings::FITTINGS_RENDER_MAX)
    {
        ui.push_id(f.fitting_id, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(fitting_display_name(&f.name));
                if ui.button("Set pilot").clicked() {
                    let p = snapshot(state, f, None, None, types);
                    duel.all_five = p.all_five;
                    duel.active = p.active;
                    duel.use_active = false;
                    duel.error = None;
                }
                if let Some(replace) = buttons(ui, duel.threats.len(), "saved") {
                    pick = Some((replace, Profile::fit(f, None, None, None, None, types)));
                }
            });
        });
    }
    let paste = ui.label("Opponent fitting · EFT or DNA");
    let edit = ui
        .add(
            egui::TextEdit::multiline(&mut duel.paste)
                .char_limit(MAX_EFT_IMPORT_BYTES)
                .desired_rows(2),
        )
        .labelled_by(paste.id);
    state.text_input_focused |= edit.has_focus();
    ui.horizontal_wrapped(|ui| {
        if let Some(replace) = buttons(ui, duel.threats.len(), "pasted") {
            let profile = match parse_import(&duel.paste, types) {
                EftImportOutcome::Imported(d) if d.report.issues.is_empty() => {
                    Profile::fit(&d.to_character_fitting(), Some(&d), None, None, None, types)
                }
                _ => None,
            };
            pick = Some((replace, profile));
        }
    });
    match pick {
        Some((replace, Some(profile))) => {
            if replace {
                duel.threats.clear();
            }
            duel.threats.push(profile);
            duel.error = None;
            duel.paste.clear();
        }
        Some((_, None)) => {
            duel.error = Some("Could not resolve this fitting · Opponents unchanged")
        }
        _ => {}
    }
}

fn buttons(ui: &mut Ui, count: usize, source: &str) -> Option<bool> {
    if ui.button(format!("Replace with {source} fit")).clicked() {
        Some(true)
    } else if ui
        .add_enabled(
            count < MAX_THREATS,
            Button::new(format!("Add {source} opponent")),
        )
        .clicked()
    {
        Some(false)
    } else {
        None
    }
}

fn configure(ui: &mut Ui, title: &str, ship: &mut Hull) {
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        widgets::section_title(ui, title);
        let mut web = ship.web_m > 0.;
        if ui.checkbox(&mut web, "Web").changed() {
            ship.web_m = if web { 10_000. } else { 0. };
            ship.web_strength = 0.6;
            ship.web_gj_s = 1.;
        }
        let mut scram = ship.scram_m > 0.;
        if ui.checkbox(&mut scram, "Scram").changed() {
            ship.scram_m = if scram { 9_000. } else { 0. };
            ship.scram_gj_s = 1.;
        }
        if ui.button("No neutralizers").clicked() {
            ship.neuts.clear();
        }
        if ui.button("Two medium").clicked() {
            ship.neuts = vec![medium_neut(); 2];
        }
        if ui.button("Heavy").clicked() {
            ship.neuts = vec![Neut {
                gj: 600.,
                cost_gj: 400.,
                cycle_s: 24,
                reach_m: 25_000.,
            }];
        }
        ui.label(format!("{} pulses per cycle", ship.neuts.len()));
        ui.selectable_value(&mut ship.pod, None, "No pod");
        ui.selectable_value(&mut ship.pod, Some(SCARAB_POD_S), "Small pod");
        ui.selectable_value(&mut ship.pod, Some(SCARAB_POD_M), "Medium pod");
    });
    ui.horizontal_wrapped(|ui| {
        if ui.button("No injection").clicked() {
            ship.injector = None;
        }
        for gj in [200, 400, 800] {
            if ui.button(format!("Inject {gj} GJ")).clicked() {
                ship.injector = Some(Injector {
                    gj: gj as f64,
                    cycle_s: 12,
                    charges: 1,
                    reload_s: 10,
                });
            }
        }
        if let Some(i) = ship.injector.as_mut() {
            ui.label(format!(
                "{:.0} GJ every {} s · {} s reload",
                i.gj, i.cycle_s, i.reload_s
            ));
            ui.add(Slider::new(&mut i.charges, 1..=10).text("Charges per magazine"));
        }
    });
    ui.horizontal_wrapped(|ui| {
        if ui.button("Dual ancillary shield").clicked() {
            ship.repairs = vec![
                Repair {
                    layer: 0,
                    hp: 80.,
                    cost_gj: 0.,
                    cycle_s: 3,
                    charges: 9
                };
                2
            ];
        }
        if ui.button("Ancillary armor").clicked() {
            ship.repairs = vec![Repair {
                layer: 1,
                hp: 156.,
                cost_gj: 40.,
                cycle_s: 5,
                charges: 8,
            }];
        }
        if ui.button("No repairs").clicked() {
            ship.repairs.clear();
        }
        if ui.button("Use 85 damage/s turret").clicked() {
            ship.weapons = Profile::preset().ship.weapons;
        }
    });
    for (i, r) in ship.repairs.iter_mut().enumerate() {
        ui.horizontal_wrapped(|ui| {
            ui.label(format!(
                "Repair {} · {:.0} HP every {} s · {:.0} GJ",
                i + 1,
                r.hp,
                r.cycle_s,
                r.cost_gj
            ));
            if r.charges > 0 {
                ui.add(Slider::new(&mut r.charges, 1..=12).text("Cycles per 60 s reload"));
            }
        });
    }
}
