use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::state::AppState,
    fitting::dogma_catalogue::shared_bundled_dogma,
    names::{sde::Sde, FittingTypes, NameResolver},
};

fn panel(size: (f32, f32)) -> Harness<'static, AppState> {
    let sde = Sde::load_bundled().unwrap();
    let types = FittingTypes::shared_bundled().unwrap();
    let dogma = shared_bundled_dogma().unwrap();
    let resolver = NameResolver::default();
    let mut app = AppState::new(false);
    app.session.open();
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, app| {
                mimir::ui::session::show(ui, app, &sde, &resolver, Some((&types, &dogma)))
            },
            app,
        )
}

#[test]
fn session_next_step_paste_example_and_unverified_labels() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        h.state_mut().session.paste = "[Rifter, Fictional]\nDamage Control II".into();
        h.get_by_label("Check requirements offline").click();
        h.run_steps(3);
        h.get_by_label("Prepare one Rifter");
        h.get_by_label("Damage Control II × 1");
        h.get_by_label("Link a pilot for a personal answer");
        assert!(h.state().characters.is_empty() && !h.state().login_requested);
        h.get_by_label("Try fictional example").click();
        h.run_steps(3);
        h.get_by_label("Fictional example · offline");
        h.get_by_label("Sol · Prepare at Jita · 12 min");
        h.get_by_label("120 min training");
        h.get_by_label("Within 100.00 ISK ceiling");
        h.get_by_label("Open plan").click();
        h.run_steps(3);
        h.get_by_label("Plan for Sol");
        h.get_by_label("Remove market page").click();
        h.run_steps(3);
        h.get_by_label("No verified step in this window");
        h.get_by_label("Prices unknown · refresh station quotes");
        assert!(h.query_by_label("Within 100.00 ISK ceiling").is_none());
        assert!(h.query_by_label("Plan for Sol").is_none());
        h.get_by_label("Return to my fit").click();
        h.run_steps(3);
        h.get_by_label("Prepare one Rifter");
        assert!(h.state().session.goal.pilots.is_empty());
    }
}

#[test]
fn session_next_step_keyboard_entry_from_real_dashboard_preserves_offline_demo() {
    harness::warm_dogma();
    let mut app = harness::demo_app();
    app.state.demo = false;
    let mut h = harness::shell_harness(app, (1280., 800.));
    h.run_steps(3);
    h.get_by_label("Try offline demo");
    h.get_by_label("Plan tonight · paste a fit offline").focus();
    h.step();
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    h.get_by_label("Check requirements offline");
    h.get_by_label("Try fictional example").click();
    h.run_steps(3);
    h.get_by_label("Sol · Prepare at Jita · 12 min");
    assert!(!h.state().state.demo && h.state().state.characters.is_empty());
    h.get_by_label("Back to dashboard").click();
    h.run_steps(3);
    h.get_by_label("Try offline demo");
    assert!(!h.state().state.login_requested);
}

#[cfg(target_os = "linux")]
#[test]
fn session_next_step_success_and_incomplete_snapshots() {
    if !harness::adapter_available_or_skip("Session planner") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut h = panel(size);
        h.set_render_cursor(false);
        h.get_by_label("Try fictional example").click();
        h.run_steps(3);
        for variant in ["ready", "incomplete"] {
            if variant == "incomplete" {
                h.get_by_label("Remove market page").click();
                h.run_steps(3);
            }
            h.snapshot_options(
                format!("card_688/{variant}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
