use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::state::{AppState, View},
    esi::models::{CharacterFitting, FittingItem},
    fitting::{shared_bundled_dogma, variants::Roll, ModuleState},
    names::FittingTypes,
};

fn panel(hot: bool, size: (f32, f32)) -> Harness<'static, AppState> {
    let types = FittingTypes::shared_bundled().unwrap();
    let dogma = shared_bundled_dogma().unwrap();
    let mut state = AppState::new(true);
    let fit = CharacterFitting {
        ship_type_id: 587,
        name: "Patrol".into(),
        items: vec![FittingItem {
            type_id: 527,
            quantity: 1,
            flag: "MedSlot0".into(),
        }],
        ..Default::default()
    };
    state.variants.start(&fit, None, None, "");
    let editor = state.variants.editor.as_mut().unwrap();
    editor.variant.name = "Long reach".into();
    let slot = editor.variant.slots.get_mut("MedSlot0").unwrap();
    slot.roll = Some(
        Roll::parse(
            "CPU=27.5\nRange=11000\nSpeed factor=-63\nActivation cost=7.5",
            527,
            &dogma,
        )
        .unwrap(),
    );
    if hot {
        slot.state = ModuleState::Overheated;
    }
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| mimir::ui::fit_variants::show(ui, state, &types, &dogma),
            state,
        )
}

#[test]
fn local_fit_variants_roll_and_heat_labels_match_wheel() {
    let mut h = panel(false, (1280., 800.));
    h.run_steps(3);
    for label in [
        "Fit comparison",
        "Baseline",
        "Variant",
        "Change",
        "Changed input",
        "Save locally",
        "Abyssal roll",
        "CPU 27.5/130.0 tf",
        "Medium Slot 1: Stasis Webifier II (Online)",
        "11,000 m",
    ] {
        h.get_by_label(label);
    }
    h.get_by_label("Medium Slot 1: Stasis Webifier II (Online)")
        .click();
    h.run_steps(3);
    h.get_by_label("Medium Slot 1: Stasis Webifier II (Active)");
    let mut hot = panel(true, (1280., 800.));
    hot.run_steps(3);
    hot.get_by_label("Ship statistics include heat · Heated module inputs are not listed");
    assert!(hot.query_by_label("11,000 m").is_none());
    hot.get_by_label("Medium Slot 1: Stasis Webifier II (Overheated)")
        .click();
    hot.run_steps(3);
    hot.get_by_label("CPU 0.0/130.0 tf");
    hot.get_by_label("Medium Slot 1: Stasis Webifier II (Offline)");
}

#[test]
fn local_fit_variants_saved_fit_opens_comparison_without_game_write() {
    harness::warm_shared_catalogues();
    let mut h = harness::shell_harness(harness::demo_app(), (1280., 800.));
    harness::show_view(&mut h, View::Fittings);
    h.get_by_label("Fork fit").click();
    h.run_steps(4);
    h.get_by_label("Save locally").click();
    h.run_steps(4);
    h.get_by_label("Saved locally · Game fit unchanged");
    assert!(h.state().state.fittings_write_requested.is_none());
    h.get_by_label("Back to fittings").click();
    h.run_steps(3);
    h.get_by_label("Fork fit");
    h.get_by_label("Local variants").click();
    h.run_steps(3);
    h.get_by_label("Local variant").click();
    h.run_steps(3);
    h.get_by_label("Delete variant").click();
    h.run_steps(3);
    h.get_by_label("Confirm delete").click();
    h.run_steps(3);
    h.get_by_label("Deleted local variant");
    assert!(h.state().state.fittings_write_requested.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn local_fit_variants_comparison_snapshots() {
    if !harness::adapter_available_or_skip("Local fit comparison") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, hot) in [("rolled", false), ("unsupported", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(hot, size);
            h.run_steps(3);
            h.snapshot_options(
                format!("card_689/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
