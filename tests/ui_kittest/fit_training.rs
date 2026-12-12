use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::{
        fit_training::{FitTraining, PilotSnapshot},
        state::AppState,
    },
    esi::models::{CharacterAttributes, CharacterSkills, Skill, SkillQueueItem},
    names::sde::Sde,
    skills::{plans::SkillPlanEntry, prereqs::FitRequirements},
    storage::repositories::CharacterRow,
};

fn panel(incomplete: bool, size: (f32, f32)) -> Harness<'static, AppState> {
    let sde = Sde::load_bundled().unwrap();
    let mut state = AppState::new(true);
    let mut review = FitTraining::new(
        "Scout",
        FitRequirements {
            entries: [3300, 3301]
                .map(|skill_id| SkillPlanEntry {
                    skill_id,
                    target_level: 3,
                })
                .into(),
            gaps: if incomplete {
                vec!["Unknown fitted item".into()]
            } else {
                vec![]
            },
        },
    );
    for (id, name) in [(1, "Vale"), (2, "Sol")] {
        state.characters.push(CharacterRow {
            character_id: id,
            name: name.into(),
            is_active: id == 1,
            ..Default::default()
        });
        let level = if id == 1 { 2 } else { 3 };
        let skills = [
            Skill {
                skill_id: 3300,
                trained_skill_level: level,
                active_skill_level: level,
                skillpoints_in_skill: if id == 1 { 4400 } else { 8000 },
            },
            Skill {
                skill_id: 3301,
                trained_skill_level: 2,
                active_skill_level: 2,
                skillpoints_in_skill: 2600,
            },
        ];
        let queue = if id == 1 {
            vec![SkillQueueItem {
                skill_id: 3300,
                finished_level: 3,
                start_date: Some("2026-11-28T12:00:00Z".into()),
                finish_date: Some("2026-11-28T14:00:00Z".into()),
                ..Default::default()
            }]
        } else {
            vec![]
        };
        review.pilots.insert(
            id,
            PilotSnapshot {
                skills: Some(CharacterSkills {
                    skills: skills.into(),
                    ..Default::default()
                }),
                queue: Some(queue),
                attributes: Some(CharacterAttributes {
                    perception: 20,
                    willpower: 20,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        review.eligible.insert(id);
    }
    review.selected = Some(1);
    review.requested = false;
    state.active_character_id = Some(1);
    state.fit_training = Some(review);
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| mimir::ui::fit_training::show(ui, state, &sde),
            state,
        )
}

#[test]
fn fit_training_gap_comparison_labels_and_unknown_coverage() {
    let mut ready = panel(false, (1280., 800.));
    ready.run_steps(2);
    for label in [
        "Earliest eligible · Sol",
        "1 skill left after the queue",
        "Gunnery",
        "Small Hybrid Turret",
        "Queued",
        "Missing",
        "Save local plan",
        "Copy skill list",
    ] {
        ready.get_by_label(label);
    }
    ready.get_by_label("Sol").click();
    ready.run_steps(3);
    ready.get_by_label("Sol · Prerequisites first");
    assert_eq!(ready.state().active_character_id, Some(1));
    ready
        .get_by_label("Compare hypothetical remap or implants")
        .click();
    ready.run_steps(3);
    ready.get_by_label("Unchanged");
    ready.get_by_label("Hypothetical");
    let mut unknown = panel(true, (1280., 800.));
    unknown.run_steps(2);
    unknown.get_by_label("Unknown fitted item");
    unknown.get_by_label("Gunnery");
    assert!(unknown.query_by_label("Earliest eligible · Sol").is_none());
}

#[test]
fn fit_training_gap_open_saved_fit_and_return_without_switching_pilots() {
    harness::warm_shared_catalogues();
    let mut app = harness::shell_harness(harness::demo_app(), (1280., 800.));
    harness::show_view(&mut app, mimir::app::state::View::Fittings);
    let original = app.state().state.active_character_id;
    app.get_by_label("Train for fit").click();
    app.run_steps(4);
    app.get_by_label("No confirmed ready date");
    app.get_by_label("Close comparison").click();
    app.run_steps(3);
    app.get_by_label("Train for fit");
    assert_eq!(app.state().state.active_character_id, original);
    assert!(app.state().state.fit_training.is_none());
}

#[test]
fn fit_training_gap_comparison_snapshots() {
    if !harness::adapter_available_or_skip("Fit training snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, incomplete) in [("ready", false), ("unknown", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(incomplete, size);
            h.run_steps(2);
            h.snapshot_options(
                format!("card_683/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
