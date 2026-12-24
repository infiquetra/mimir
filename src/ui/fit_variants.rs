//! One explicit comparison replaces the read-only fit detail, including the
//! wheel. Local edits never dispatch a game fitting write.
use super::{
    canvases::radial_fit::{
        module_state_label, next_module_state, show_radial_instrument, variant_wheel, WheelRing,
    },
    fittings::{fitting_display_name, fitting_to_dna, fitting_to_eft},
    tokens::TOKENS,
    widgets,
};
use crate::{
    app::{
        state::AppState,
        variants::{Action, Editor},
    },
    esi::models::CharacterFitting,
    fitting::{
        editor::{load_variant_charge, replace_variant_module},
        variants::{Comparison, Metric, Roll, Values, Variant, FIELDS},
        DogmaCatalogue, ImportedFitting, ModuleState,
    },
    names::{resolver::is_displayable_name, FittingTypes, NameResolver},
};

pub(super) fn start(
    state: &mut AppState,
    fit: &CharacterFitting,
    draft: Option<&ImportedFitting>,
    flag: Option<String>,
) {
    state.variants.start(
        fit,
        draft,
        state.skills.as_ready().map(|s| &s.skills),
        &state.sde_release,
    );
    if let (Some(flag), Some(editor)) = (flag, state.variants.editor.as_mut()) {
        cycle(editor, flag);
    }
}
fn cycle(editor: &mut Editor, flag: String) {
    editor.select(flag);
    if let Some(slot) = editor.variant.slots.get_mut(&editor.flag) {
        slot.state = next_module_state(slot.state);
        tracing::debug!("[FITTING] cycled local module state");
    }
}

pub(super) fn library(ui: &mut egui::Ui, state: &mut AppState) {
    let desk = &mut state.variants;
    ui.horizontal_wrapped(|ui| {
        if ui
            .selectable_label(desk.library.is_some(), "Local variants")
            .clicked()
            && desk.library.take().is_none()
        {
            desk.action = Some(Action::List);
        }
        if let Some(list) = &desk.library {
            if list.is_empty() {
                ui.label("Fork a saved fit or draft to get started");
            }
            for (id, name) in list {
                if ui
                    .push_id(id, |ui| ui.button(fitting_display_name(name)))
                    .inner
                    .clicked()
                {
                    desk.action = Some(Action::Open(*id));
                }
            }
        }
        if let Some(msg) = desk.notice {
            ui.label(msg);
        }
    });
}

fn resolver(v: &Variant, types: &FittingTypes) -> NameResolver {
    let mut names = NameResolver::default();
    let mut add = |id| {
        if let Some(row) = types
            .lookup_by_id(id)
            .filter(|r| is_displayable_name(&r.name))
        {
            names.insert(id, row.name.clone());
        }
    };
    add(v.source().ship_type_id);
    for item in &v.source().items {
        add(item.type_id);
    }
    for (flag, slot) in &v.slots {
        add(slot.type_id);
        if let Some(id) = slot.charge {
            add(id);
        }
        if let Some(id) = v.baseline_charge(flag) {
            add(id);
        }
    }
    names
}

fn slot_name(flag: &str) -> String {
    for ring in WheelRing::ALL {
        if let Some(n) = flag
            .strip_prefix(ring.flag_prefix())
            .and_then(|s| s.parse::<u16>().ok())
        {
            return format!("{} {}", ring.slot_word(), u32::from(n) + 1);
        }
    }
    "Unknown slot".into()
}

fn number(n: f64, unit: &str) -> String {
    let n = if n.abs() < 1e-9 { 0.0 } else { n };
    let value = if n.fract() == 0.0 && n.abs() < 1e15 {
        widgets::format_count(n as i64)
    } else {
        // Small rolled values need their decimals; large ones do not.
        let decimals = match n.abs() {
            v if v < 10.0 => 4,
            v if v < 100.0 => 2,
            _ => 1,
        };
        format!("{n:.decimals$}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    };
    format!("{value} {unit}")
}

fn row(ui: &mut egui::Ui, label: &str, unit: &str, pair: Values, source: &str) {
    let fmt = |x: Option<f64>| x.map_or_else(|| "Unsupported".into(), |n| number(n, unit));
    ui.label(label);
    ui.label(widgets::numeric_text(fmt(pair.baseline)).color(TOKENS.text_muted));
    ui.label(widgets::numeric_text(fmt(pair.value)));
    let delta = pair.delta();
    let change = delta.map_or_else(
        || "—".into(),
        |d| format!("{}{}", if d > 0.0 { "+" } else { "" }, number(d, unit)),
    );
    let changed = delta.is_some_and(|x| x.abs() > 1e-8);
    ui.label(widgets::numeric_text(change).color(if changed {
        TOKENS.cyan_telemetry
    } else {
        TOKENS.text_muted
    }));
    ui.label(if delta.is_none() || changed {
        source
    } else {
        "—"
    });
    ui.end_row();
}

fn table(ui: &mut egui::Ui, editor: &Editor, diff: &Comparison, names: &NameResolver) {
    let v = &editor.variant;
    let mut changes = Vec::new();
    for (flag, slot) in &v.slots {
        let original = v.source().items.iter().find(|r| r.flag == *flag);
        if original.is_some_and(|o| o.type_id != slot.type_id) {
            changes.push(names.name(slot.type_id));
        }
        if slot.state == ModuleState::Offline {
            changes.push(format!(
                "{} · {}",
                slot_name(flag),
                module_state_label(slot.state)
            ));
        }
    }
    if v.baseline_skills().is_some() != v.skills.is_some() {
        changes.push("Pilot skills".into());
    }
    widgets::section_title(ui, "Ship statistics");
    if diff.heated_inputs {
        ui.colored_label(
            TOKENS.warning,
            "Ship statistics include heat · Heated module inputs are not listed",
        );
    }
    egui::Grid::new("variant_stats")
        .striped(true)
        .min_col_width((ui.available_width() * 0.16).clamp(86., 150.))
        .max_col_width((ui.available_width() * 0.23).max(120.))
        .min_row_height(17.)
        .spacing([12.0, 5.0])
        .show(ui, |ui| {
            for label in [
                "Statistic",
                "Baseline",
                "Variant",
                "Change",
                "Changed input",
            ] {
                ui.colored_label(TOKENS.brass_sight, label);
            }
            ui.end_row();
            for key in Metric::ALL {
                let (label, unit) = key.label();
                let rolled = match key {
                    Metric::CpuUsed => Some(50),
                    Metric::PowerUsed => Some(30),
                    _ => None,
                };
                let mut inputs = changes.clone();
                if key == Metric::Velocity && v.implant.is_some() {
                    inputs.push("Navigation NN-603".into());
                }
                for r in diff.rolls.iter().filter(|r| {
                    Some(r.attribute) == rolled
                        && r.values.delta().is_some_and(|d| d != 0.0)
                        && v.slots[&r.flag].state != ModuleState::Offline
                }) {
                    inputs.push(format!("{} · Roll", slot_name(&r.flag)));
                }
                if diff[key].delta().is_none() {
                    inputs = vec!["Missing rules".into()];
                } else if inputs.is_empty() {
                    inputs.push("Pilot skills".into());
                }
                row(ui, label, unit, diff[key], &inputs.join(", "));
            }
            if !diff.rolls.is_empty() {
                ui.colored_label(TOKENS.brass_sight, "Module inputs");
                ui.end_row();
            }
            for r in &diff.rolls {
                let source = if r.values.value.is_none()
                    && matches!(
                        v.slots[&r.flag].state,
                        ModuleState::Offline | ModuleState::Overheated
                    ) {
                    module_state_label(v.slots[&r.flag].state).to_owned()
                } else if let Some(charge) = v.slots[&r.flag].charge.filter(|_| r.attribute == 54) {
                    names.name(charge)
                } else {
                    slot_name(&r.flag)
                };
                row(ui, r.label, r.unit, r.values, &source);
            }
        });
    ui.add_space(6.);
    ui.colored_label(TOKENS.text_muted,"Damage counts modules set to active, before range and tracking. Module inputs are base values with loaded range modifiers.");
}

fn export(ui: &mut egui::Ui, v: &Variant, names: &NameResolver) {
    let fit = v.selected();
    ui.menu_button("Export", |ui| {
        ui.set_max_width(330.);
        ui.label(v.export_notice());
        if let Some(eft) = fitting_to_eft(&fit, names) {
            if eft.skipped_unknown + eft.skipped_empty > 0 {
                ui.colored_label(TOKENS.warning, "EFT skips unknown or empty items");
            }
            if ui.button("Copy as EFT").clicked() {
                ui.ctx().copy_text(eft.text);
                ui.close();
            }
        }
        if let Some(dna) = fitting_to_dna(&fit) {
            if dna.skipped_empty + dna.skipped_unsupported + dna.skipped_capped > 0 {
                ui.colored_label(TOKENS.warning, "DNA skips unsupported or excess items");
            }
            if ui.button("Copy as DNA").clicked() {
                ui.ctx().copy_text(dna.text);
                ui.close();
            }
        }
    });
}

fn field(ui: &mut egui::Ui, text: &mut String, label: &str, width: f32) -> bool {
    let response = ui.add(
        egui::TextEdit::singleline(text)
            .desired_width(width)
            .char_limit(90)
            .hint_text(label),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, label));
    response.has_focus()
}

fn edit_roll(ui: &mut egui::Ui, state: &mut AppState, editor: &mut Editor, cat: &DogmaCatalogue) {
    let Some(slot) = editor.variant.slots.get_mut(&editor.flag) else {
        return;
    };
    widgets::section_title(ui, "Abyssal roll");
    let fields = FIELDS
        .iter()
        .filter(|(attr, _, _)| cat.attribute(slot.type_id, *attr).is_some())
        .map(|(_, key, unit)| format!("{key} ({unit})"))
        .collect::<Vec<_>>();
    ui.colored_label(TOKENS.text_muted, fields.join("  ·  "));
    ui.horizontal(|ui| {
        let edit = ui.add(
            egui::TextEdit::multiline(&mut editor.manual)
                .char_limit(2048)
                .desired_width(284.)
                .desired_rows(2)
                .hint_text("One per line, e.g. CPU = 27.5"),
        );
        edit.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Manual roll attributes")
        });
        state.text_input_focused |= edit.has_focus();
        if ui.button("Apply roll").clicked() {
            state.variants.notice = Some(match Roll::parse(&editor.manual, slot.type_id, cat) {
                Ok(roll) => {
                    editor.pending = None;
                    slot.roll = Some(roll);
                    editor.manual.clear();
                    "Manual roll applied locally"
                }
                Err(message) => message,
            });
        }
        if ui.button("Clear roll").clicked() {
            editor.pending = None;
            slot.roll = None;
            editor.manual.clear();
            state.variants.notice = None;
        }
    });
    if !state.demo {
        ui.horizontal_wrapped(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut editor.lookup)
                    .password(true)
                    .char_limit(128)
                    .hint_text("Paste showinfo:type//item"),
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Public dynamic item link")
            });
            state.text_input_focused |= response.has_focus();
            if ui
                .add_enabled(
                    editor.pending.is_none(),
                    egui::Button::new(if state.offline {
                        "Read cached item"
                    } else {
                        "Resolve public item"
                    }),
                )
                .clicked()
            {
                let raw = std::mem::take(&mut editor.lookup);
                let pair = raw
                    .trim()
                    .trim_start_matches("showinfo:")
                    .split_once("//")
                    .and_then(|(a, b)| Some((a.parse::<i64>().ok()?, b.parse::<i64>().ok()?)));
                if let Some((kind, item)) = pair.filter(|(a, b)| *a > 0 && *b > 0) {
                    state.variants.action = Some(Action::Resolve(kind, item));
                } else {
                    state.variants.notice = Some("Paste a showinfo link for one rolled module");
                }
            }
            if editor.pending.is_some() {
                ui.spinner();
            }
        });
    }
}

fn edit_slot(
    ui: &mut egui::Ui,
    state: &mut AppState,
    editor: &mut Editor,
    types: &FittingTypes,
    cat: &DogmaCatalogue,
    names: &NameResolver,
) {
    let mut selected = editor.flag.clone();
    ui.horizontal_wrapped(|ui| {
        let label = |flag: &str| {
            format!(
                "{} · {}",
                slot_name(flag),
                names.name(editor.variant.slots[flag].type_id)
            )
        };
        let picker = egui::ComboBox::from_id_salt("variant_slot")
            .selected_text(label(&editor.flag))
            .show_ui(ui, |ui| {
                for flag in editor.variant.slots.keys() {
                    ui.selectable_value(&mut selected, flag.clone(), label(flag));
                }
            });
        picker
            .response
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, "Fitted module"));
        editor.select(selected);
        let slot = editor.variant.slots.get_mut(&editor.flag).unwrap();
        for s in [
            ModuleState::Online,
            ModuleState::Active,
            ModuleState::Overheated,
            ModuleState::Offline,
        ] {
            ui.selectable_value(&mut slot.state, s, module_state_label(s));
        }
        if let Some(id) = slot.charge {
            ui.colored_label(TOKENS.cyan_telemetry, names.name(id));
        }
        if let Some(roll) = &slot.roll {
            ui.colored_label(
                TOKENS.brass_sight,
                if roll.public_item {
                    "Public roll"
                } else {
                    "Manual roll"
                },
            );
        }
        ui.menu_button("Replace or load", |ui| {
            state.text_input_focused |=
                field(ui, &mut editor.replacement, "Exact module name", 218.);
            if ui.button("Replace module").clicked() {
                state.variants.notice = Some(
                    match replace_variant_module(slot, &editor.replacement, types) {
                        Ok(()) => {
                            editor.pending = None;
                            editor.manual.clear();
                            ui.close();
                            "Replaced locally"
                        }
                        Err(message) => message,
                    },
                );
            }
            ui.separator();
            state.text_input_focused |= field(ui, &mut editor.charge, "Exact charge name", 218.);
            if ui.button("Load charge").clicked() {
                state.variants.notice = Some(
                    match load_variant_charge(slot, &editor.charge, types, cat) {
                        Ok(()) => {
                            ui.close();
                            "Charge loaded locally"
                        }
                        Err(message) => message,
                    },
                );
            }
            if ui.button("Unload charge").clicked() {
                slot.charge = None;
                ui.close();
            }
        });
    });
}

pub fn show(ui: &mut egui::Ui, state: &mut AppState, types: &FittingTypes, cat: &DogmaCatalogue) {
    let Some(mut editor) = state.variants.editor.take() else {
        return;
    };
    let mut back = false;
    let names = resolver(&editor.variant, types);
    ui.horizontal_wrapped(|ui| {
        if ui.button("Back to fittings").clicked() {
            back = true;
        }
        widgets::section_title(ui, "Fit comparison");
        state.text_input_focused |= field(ui, &mut editor.variant.name, "Variant name", 175.);
        if ui
            .add_enabled(editor.pending.is_none(), egui::Button::new("Save locally"))
            .clicked()
        {
            state.variants.action = Some(Action::Save);
        }
        if let Some(id) = editor.id {
            if ui.button("Fork variant").clicked() {
                editor.id = None;
                editor.variant.name = format!(
                    "{} copy",
                    editor.variant.name.chars().take(85).collect::<String>()
                );
                state.variants.notice = Some("New copy · Save locally to keep it");
                editor.confirming = false;
            }
            if editor.confirming {
                if ui.button("Confirm delete").clicked() {
                    state.variants.action = Some(Action::Delete(id));
                }
                if ui.button("Cancel").clicked() {
                    editor.confirming = false;
                }
            } else if ui.button("Delete variant").clicked() {
                editor.confirming = true;
            }
        }
        export(ui, &editor.variant, &names);
        if ui.button("Duel variant").clicked() {
            super::duel::launch(
                state,
                &editor.variant.selected(),
                None,
                Some(&editor.variant),
                Some(types),
            );
        }
    });
    if back {
        state.variants = Default::default();
        return;
    }
    let v = &mut editor.variant;
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(
            TOKENS.brass_sight,
            format!(
                "{} · {}",
                names.name(v.source().ship_type_id),
                fitting_display_name(&v.source().name)
            ),
        );
        ui.label(if v.baseline_skills().is_none() {
            "Baseline · No skills"
        } else {
            "Baseline · Pilot snapshot"
        });
        ui.separator();
        if ui
            .selectable_label(v.skills.is_none(), "No skills")
            .clicked()
        {
            v.skills = None;
        }
        if ui
            .add_enabled(
                state.skills.as_ready().is_some(),
                egui::Button::selectable(v.skills.is_some(), "Pilot skills"),
            )
            .clicked()
        {
            v.skills = state.skills.as_ready().map(|s| s.skills.clone());
        }
        let mut implant = v.implant.is_some();
        if ui.checkbox(&mut implant, "Navigation NN-603").changed() {
            v.implant = implant.then_some(13237);
        }
        ui.colored_label(
            TOKENS.text_muted,
            if state.sde_release.is_empty() {
                "Bundled rules"
            } else {
                &state.sde_release
            },
        );
    });
    if v.revision != state.sde_release {
        ui.colored_label(
            TOKENS.warning,
            "Reference data changed · Both columns use current rules",
        );
    }
    if v.skills.is_some() {
        ui.colored_label(
            TOKENS.text_muted,
            "Active pilot levels · Missing skills count as untrained",
        );
    }
    if let Some(message) = state.variants.notice {
        ui.colored_label(TOKENS.brass_sight, message);
    }
    let has_slots = !editor.variant.slots.is_empty();
    if has_slots {
        edit_slot(ui, state, &mut editor, types, cat, &names);
    }
    let v = &editor.variant;
    let selected = v.selected();
    let names = resolver(v, types);
    let diff = v.compare(cat);
    let states = v
        .slots
        .iter()
        .map(|(flag, slot)| ((selected.fitting_id, flag.clone()), slot.state))
        .collect();
    let model = variant_wheel(&selected, types, &names, &states, &diff);
    let mut clicked = None;
    let mut wheel = |ui: &mut egui::Ui| {
        widgets::card(ui, |ui| {
            widgets::section_title(ui, "Variant · Shield");
            clicked = show_radial_instrument(ui, &model, "local_variant", 375., "Shield");
            egui::Grid::new("variant_roll_summary")
                .min_row_height(17.)
                .spacing([20., 4.])
                .show(ui, |ui| {
                    for r in diff.rolls.iter().filter(|r| r.flag == editor.flag) {
                        if let Some(d) = r.values.delta().filter(|d| d.abs() > 1e-8) {
                            ui.label(r.label);
                            ui.label(
                                widgets::numeric_text(format!(
                                    "{}{}",
                                    if d > 0.0 { "+" } else { "" },
                                    number(d, r.unit)
                                ))
                                .color(TOKENS.cyan_telemetry),
                            );
                            ui.end_row();
                        }
                    }
                });
        });
    };
    ui.add_space(5.);
    let width = ui.available_width();
    if width >= 920. {
        ui.horizontal_top(|ui| {
            let left = (width * 0.30).clamp(270., 380.);
            ui.vertical(|ui| {
                ui.set_width(left);
                wheel(ui);
            });
            ui.vertical(|ui| {
                ui.set_width(width - left - ui.spacing().item_spacing.x);
                widgets::card(ui, |ui| table(ui, &editor, &diff, &names));
            });
        });
    } else {
        wheel(ui);
        widgets::card(ui, |ui| table(ui, &editor, &diff, &names));
    }
    if let Some(flag) = clicked {
        cycle(&mut editor, flag);
    }
    if has_slots {
        widgets::card(ui, |ui| edit_roll(ui, state, &mut editor, cat));
    }
    state.variants.editor = Some(editor);
}
