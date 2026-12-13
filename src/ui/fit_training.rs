//! Inspect a frozen fitting against linked pilots without selecting another character.
use super::{tokens::TOKENS, widgets};
use crate::{
    app::{fit_training::FitTraining, state::AppState},
    esi::models::{CharacterAttributes, CharacterFitting},
    fitting::{dogma_catalogue::DogmaCatalogue, eft::ImportedFitting},
    names::{resolver::is_displayable_name, sde::Sde},
    skills::{
        plans::export_training,
        training::{FitTimeline, TrainingState},
    },
};
use chrono::{DateTime, Utc};

pub(super) fn launch(
    ui: &mut egui::Ui,
    state: &mut AppState,
    sde: &Sde,
    dogma: Option<&DogmaCatalogue>,
    saved: &CharacterFitting,
    draft: Option<&ImportedFitting>,
) {
    let label = if draft.is_some() {
        "Train for draft"
    } else {
        "Train for fit"
    };
    if ui
        .add_enabled(dogma.is_some(), egui::Button::new(label))
        .on_disabled_hover_text("Fitting rules are unavailable")
        .on_hover_text(
            "Compare linked pilots’ skills, queues and attributes without changing the game queue",
        )
        .clicked()
    {
        if let Some(catalogue) = dogma {
            let name = super::fittings::fitting_display_name(&saved.name);
            let mut review = FitTraining::for_fit(&name, saved, draft, sde, catalogue);
            review.selected = state.active_character_id;
            state.fit_training = Some(review);
        }
    }
}

fn stamp(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d %H:%M").to_string()
}
fn span(minutes: i64) -> String {
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}
fn finish(t: &FitTimeline, now: DateTime<Utc>) -> String {
    match t.ready {
        Some(at) if at <= now => "Ready now".into(),
        Some(at) => format!("{} · {}", stamp(at), span((at - now).num_minutes())),
        None => "Date unknown".into(),
    }
}

/// A tabular readout beside a queue and missing-work strip. The optional
/// scenario changes only the rate after the last live queue item.
pub fn show(ui: &mut egui::Ui, state: &mut AppState, sde: &Sde) {
    let now = state.now_utc();
    if !state.demo && state.fit_training.is_some() {
        super::coverage::show_training(ui, state);
        for pilot in &state.characters {
            if !state.source_current(pilot.character_id, crate::storage::coverage::Source::Skills) {
                if let Some(snapshot) = state
                    .fit_training
                    .as_mut()
                    .and_then(|r| r.pilots.get_mut(&pilot.character_id))
                {
                    snapshot.skills = None;
                }
            }
        }
    }
    let Some(review) = state.fit_training.as_mut() else {
        return;
    };
    let mut close = false;
    ui.horizontal_wrapped(|ui| {
        close = ui.button("Close comparison").clicked();
        ui.heading(format!("Fit training · {}", review.name));
        if ui
            .add_enabled(!review.loading, egui::Button::new("Refresh pilots"))
            .clicked()
        {
            review.requested = true;
            review.eligible.clear();
            review.scenario = None;
        }
    });
    if close {
        state.fit_training = None;
        return;
    }
    if review.loading || review.requested {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Checking linked pilots");
        });
        return;
    }
    let linked = &state.characters;
    if !linked
        .iter()
        .any(|c| Some(c.character_id) == review.selected)
    {
        review.selected = state.active_character_id;
    }
    let Some(selected) = review.selected else {
        return;
    };
    let mut pilots = linked
        .iter()
        .map(|c| {
            let name = if is_displayable_name(&c.name) {
                c.name.as_str()
            } else {
                "Unknown pilot"
            };
            (
                c.character_id,
                name,
                review.timeline(c.character_id, sde, now, None),
            )
        })
        .collect::<Vec<_>>();
    pilots.sort_by_key(|(_, _, t)| (t.ready.is_none(), t.ready));
    let rules = if state.sde_release.is_empty() {
        "Bundled fitting rules"
    } else {
        state.sde_release.as_str()
    };
    ui.colored_label(
        TOKENS.text_muted,
        format!("{rules} · Bundled skill ranks · All times in UTC"),
    );
    for gap in &review.requirements.gaps {
        ui.colored_label(TOKENS.warning, gap);
    }
    widgets::card(ui, |ui| {
        if let Some((_, name, best)) = pilots.first().filter(|(_, _, t)| t.ready.is_some()) {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    TOKENS.brass_sight,
                    egui::RichText::new(format!("Earliest eligible · {name}")).strong(),
                );
                ui.monospace(finish(best, now));
                ui.label(match best.remaining.len() {
                    0 => "No new training required".into(),
                    1 => "1 skill left after the queue".into(),
                    n => format!("{n} skills left after the queue"),
                });
            });
        } else {
            ui.colored_label(TOKENS.warning, "No confirmed ready date");
        }
        ui.label("Confirm each clone can train and use the required skills. Only confirmed pilots are ranked.");
        for (id, name, t) in &pilots {
            ui.push_id(*id, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.selectable_label(*id == selected, *name).clicked() {
                        review.selected = Some(*id);
                        review.notice = None;
                        review.scenario = None;
                    }
                    let mut eligible = review.eligible.contains(id);
                    if ui
                        .checkbox(&mut eligible, "Clone eligible")
                        .on_hover_text(format!("Confirm eligibility for {name}"))
                        .changed()
                    {
                        if eligible {
                            review.eligible.insert(*id);
                        } else {
                            review.eligible.remove(id);
                        }
                    }
                    ui.monospace(finish(t, now));
                    if let (Some(start), Some(ready)) = (t.start, t.ready) {
                        let total = (ready - now).num_seconds().max(0);
                        let queued = if t.remaining.is_empty() {
                            total
                        } else {
                            (start - now).num_seconds().clamp(0, total)
                        };
                        if total > 0 {
                            let width = ui.available_width().clamp(64., 180.);
                            let (bar, _) =
                                ui.allocate_exact_size(egui::vec2(width, 6.), egui::Sense::hover());
                            let mut part = bar;
                            part.max.x = part.min.x + width * (queued as f32 / total as f32);
                            ui.painter().rect_filled(bar, 2., TOKENS.brass_sight);
                            ui.painter().rect_filled(part, 2., TOKENS.cyan_telemetry);
                            ui.colored_label(
                                TOKENS.cyan_telemetry,
                                format!("Queue {}", span(queued / 60)),
                            );
                            ui.colored_label(
                                TOKENS.brass_sight,
                                format!("New {}", span((total - queued) / 60)),
                            );
                        }
                    }
                })
            });
        }
    });
    let Some((_, name, t)) = pilots.iter().find(|(id, _, _)| *id == selected) else {
        return;
    };
    ui.horizontal_wrapped(|ui| {
        ui.heading(format!("{name} · Prerequisites first"));
        if let (Some(start), Some(ready)) = (t.start, t.ready) {
            if !t.remaining.is_empty() {
                ui.monospace(format!("Start {} · Finish {}", stamp(start), stamp(ready)));
            }
        }
    });
    for reason in &t.gaps {
        ui.colored_label(TOKENS.warning, reason);
    }
    scenario(ui, review, sde, selected, t, now);
    let entries = review.remaining(selected, t);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(entries.is_some(), egui::Button::new("Save local plan"))
            .on_hover_text(format!(
                "Save missing targets for {name} without switching pilots"
            ))
            .clicked()
        {
            review.save = true;
        }
        if ui
            .add_enabled(entries.is_some(), egui::Button::new("Copy skill list"))
            .clicked()
        {
            match export_training(sde, entries.as_deref().unwrap_or_default()) {
                Ok(text) => {
                    ui.ctx().copy_text(text);
                    review.notice = Some("Copied missing levels");
                }
                Err(reason) => review.notice = Some(reason),
            }
        }
        if let Some(note) = review.notice {
            ui.label(note);
        } else if entries.is_none() {
            ui.label(if t.ready.is_some() {
                "All required levels are trained or queued"
            } else {
                "No complete list of missing levels"
            });
        }
    });
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt("fit_training_rows")
        .show(ui, |ui| {
            egui::Grid::new("fit_training_skills")
                .min_row_height(28.)
                .spacing([20., 4.])
                .striped(true)
                .show(ui, |ui| {
                    for title in ["Skill", "Required", "Learned", "In queue", "Status"] {
                        ui.colored_label(TOKENS.text_muted, title);
                    }
                    ui.end_row();
                    for row in &t.rows {
                        ui.label(sde.skill_name_quiet(row.entry.skill_id));
                        ui.monospace(row.entry.target_level.to_string());
                        let level = |n: i32| {
                            if row.state == TrainingState::Unknown || n == 0 {
                                "—".to_string()
                            } else {
                                n.to_string()
                            }
                        };
                        ui.monospace(level(row.trained));
                        ui.monospace(level(row.queued));
                        let (ink, word) = match row.state {
                            TrainingState::Trained => (TOKENS.positive, "Trained"),
                            TrainingState::Queued => (TOKENS.cyan_telemetry, "Queued"),
                            TrainingState::Missing => (TOKENS.brass_sight, "Missing"),
                            TrainingState::Unknown => (TOKENS.warning, "Unknown"),
                        };
                        ui.colored_label(ink, word);
                        ui.end_row();
                    }
                });
        });
}

fn scenario(
    ui: &mut egui::Ui,
    review: &mut FitTraining,
    sde: &Sde,
    id: i64,
    baseline: &FitTimeline,
    now: DateTime<Utc>,
) {
    let mut enabled = review.scenario.is_some();
    if ui
        .checkbox(&mut enabled, "Compare hypothetical remap or implants")
        .changed()
    {
        review.scenario = enabled.then(|| {
            review
                .pilots
                .get(&id)
                .and_then(|p| p.attributes.clone())
                .unwrap_or(CharacterAttributes {
                    intelligence: 20,
                    perception: 20,
                    willpower: 20,
                    memory: 20,
                    charisma: 19,
                    ..Default::default()
                })
        });
    }
    if let Some(attrs) = review.scenario.as_mut() {
        ui.label("Effective attributes including implants after the queue. Existing training stays fixed.");
        ui.horizontal_wrapped(|ui| {
            for (label, value) in [
                ("Intelligence", &mut attrs.intelligence),
                ("Memory", &mut attrs.memory),
                ("Perception", &mut attrs.perception),
                ("Willpower", &mut attrs.willpower),
                ("Charisma", &mut attrs.charisma),
            ] {
                let title = ui.label(label);
                ui.add(egui::DragValue::new(value).range(1..=50))
                    .labelled_by(title.id);
            }
        });
        let alternative = review.timeline(id, sde, now, review.scenario.as_ref());
        ui.horizontal_wrapped(|ui| {
            ui.label("Unchanged");
            ui.monospace(finish(baseline, now));
            ui.colored_label(TOKENS.cyan_telemetry, "Hypothetical");
            ui.monospace(finish(&alternative, now));
        });
    }
}
