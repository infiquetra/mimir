use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::{
        deadlines::{notify::Outcome, Action, Kind, Options},
        state::{AppState, LoadState, SkillsData},
    },
    esi::models::SkillQueueItem,
    storage::repositories::CharacterRow,
};

fn panel(incomplete: bool, size: (f32, f32)) -> Harness<'static, AppState> {
    let mut state = AppState::new(true);
    let id = 910000001;
    state.characters = vec![CharacterRow {
        character_id: id,
        name: "Nova Lyra".into(),
        ..Default::default()
    }];
    state.active_character_id = Some(id);
    state.skills = LoadState::Ready(SkillsData {
        skills: Default::default(),
        queue: vec![SkillQueueItem {
            skill_id: 123456789,
            finished_level: 4,
            finish_date: (!incomplete).then(|| "2026-11-28T12:05:00Z".into()),
            ..Default::default()
        }],
    });
    let ctx = egui::Context::default();
    for action in [
        Action::Options(Options {
            local: false,
            ..Default::default()
        }),
        Action::Toggle(id, Kind::Skill, true),
        Action::Toggle(id, Kind::Queue, true),
    ] {
        state.deadlines.action = Some(action);
        state.update_deadlines(None, false, &ctx);
    }
    if incomplete {
        state.deadlines.permission = Some(Outcome::Denied);
        state.deadlines.action = Some(Action::Toggle(id, Kind::Modeled, true));
        state.update_deadlines(None, false, &ctx);
    }
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            |ui, state: &mut AppState| {
                state.update_deadlines(None, false, ui.ctx());
                mimir::ui::deadlines::show(ui, state);
            },
            state,
        )
}

#[test]
fn deadline_digest_labels_preview_and_fallback() {
    for size in harness::VIEWPORTS {
        let mut h = panel(false, size);
        h.get_by_label("2 to review");
        h.get_by_label("One queued skill level finishes.");
        h.get_by_label("The last queued skill finishes.");
        h.get_by_label("Preview .ics").click();
        h.run_steps(3);
        let preview = &h.state().deadlines.preview.as_ref().unwrap().1;
        assert!(!preview.contains("Nova Lyra") && !preview.contains("123456789"));
        h.get_by_label("Acknowledge digest").click();
        h.run_steps(3);
        h.get_by_label("0 to review");
        let h = panel(true, size);
        h.get_by_label("Permission refused · use the in-app digest");
        h.get_by_label("Modeled fuel estimate · Stale fuel or missing access · check Corporation");
        assert!(h.query_by_label("Acknowledge digest").is_none());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn deadline_digest_success_and_incomplete_snapshots() {
    if !harness::adapter_available_or_skip("Deadline digest snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, incomplete) in [("success", false), ("incomplete", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(incomplete, size);
            h.get_by_label("Deadline digest");
            h.snapshot_options(
                format!("card_687/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
