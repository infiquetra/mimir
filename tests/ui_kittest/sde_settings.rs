use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::state::AppState;

fn settings(state: AppState, size: (f32, f32)) -> Harness<'static, AppState> {
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(mimir::ui::settings::show_static_data, state)
}

fn release_state() -> AppState {
    AppState {
        sde_source: "Official CCP".into(),
        sde_release: "2026-12-01".into(),
        sde_build_number: 42,
        sde_checked_at: Some(1_764_547_200),
        sde_synced_tables: vec![
            "types".into(),
            "mapSolarSystems".into(),
            "mapStargates".into(),
        ],
        sde_updated_tables: vec!["mapStargates".into()],
        sde_status: "Sync complete".into(),
        ..Default::default()
    }
}

#[test]
fn same_build_release_settings_labels() {
    let mut h = settings(release_state(), (1280.0, 800.0));
    h.run_steps(2);
    for label in [
        "Source: Official CCP",
        "Release: 2026-12-01",
        "Checked: 2025-12-01 00:00 UTC",
        "Updated: Stargates",
        "Fitting: embedded",
    ] {
        h.get_by_label(label);
    }
}

#[test]
fn same_build_release_incomplete_settings_labels() {
    let mut state = release_state();
    state.sde_status = "SDE sync failed: missing stargates".into();
    state.sde_updated_tables.clear();
    let mut h = settings(state, (1280.0, 800.0));
    h.run_steps(2);
    for label in [
        "Status: SDE sync failed: missing stargates",
        "Release: 2026-12-01",
        "Updated: none",
    ] {
        h.get_by_label(label);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn same_build_release_settings_snapshots() {
    if !harness::adapter_available_or_skip("SDE settings snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, failed) in [("success", false), ("incomplete", true)] {
        for size in harness::VIEWPORTS {
            let mut state = release_state();
            if failed {
                state.sde_status = "SDE sync failed: missing stargates".into();
                state.sde_updated_tables.clear();
            }
            let mut h = settings(state, size);
            h.run_steps(2);
            h.snapshot_options(
                format!("card_680/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
