//! The ship numbers card: real fits, modes, budgets and warnings.

use egui_kittest::{kittest::Queryable, Harness};
use mimir::fitting::{
    live::{numbers, Pilot, Running},
    parse_eft, EftImportOutcome,
};
use mimir::names::FittingTypes;

use super::harness;

const JACKDAW: &str = "[Jackdaw, Long reach]

Ballistic Control System II
Nanofiber Internal Structure II
Ballistic Control System II

5MN Microwarpdrive II
Sensor Booster II, Scan Resolution Script
Cap Recharger II
Medium Shield Extender II
Multispectrum Shield Hardener II

Light Missile Launcher II, Caldari Navy Scourge Light Missile
Light Missile Launcher II, Caldari Navy Scourge Light Missile
Light Missile Launcher II, Caldari Navy Scourge Light Missile
Light Missile Launcher II, Caldari Navy Scourge Light Missile
Light Missile Launcher II
";

/// The card for one fit; the state is the chosen tactical mode.
fn card(eft: &str, size: (f32, f32)) -> Harness<'static, usize> {
    let types = FittingTypes::shared_bundled().expect("types");
    let EftImportOutcome::Imported(draft) = parse_eft(eft, &types) else {
        panic!("the test fit must import")
    };
    let fit = draft.to_character_fitting();
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, mode| {
                let pilot = Pilot {
                    mode: *mode,
                    ..Pilot::all_five()
                };
                let numbers = numbers(&fit, Some(&draft), None, Running::Fight, &pilot);
                mimir::ui::fit_numbers::show(ui, numbers.as_ref(), mode, "kittest");
            },
            0,
        )
}

#[test]
fn ship_numbers_switch_modes_and_name_an_empty_launcher() {
    let mut h = card(JACKDAW, (1000.0, 560.0));
    h.run_steps(3);
    for label in [
        "Ship numbers",
        "All skills at level V (yours are not loaded)",
        "Total damage",
        "Effective hit points",
        "1 weapon has no ammunition loaded, so its damage is missing.",
    ] {
        h.get_by_label(label);
    }
    h.get_by_label("Propulsion").click();
    h.run_steps(3);
    assert_eq!(*h.state(), 1);
    h.check_accessibility();
}

#[test]
fn ship_numbers_wrap_in_a_narrow_pane() {
    let mut h = card(JACKDAW, (560.0, 900.0));
    h.run_steps(3);
    harness::check_paint_bounds(&h.output().shapes, (560.0, 900.0)).expect("inside the pane");
}

#[cfg(target_os = "linux")]
#[test]
fn ship_numbers_snapshots() {
    if !harness::adapter_available_or_skip("ship numbers snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, size) in [("wide", (1000.0, 560.0)), ("narrow", (560.0, 900.0))] {
        let mut h = card(JACKDAW, size);
        h.run_steps(3);
        h.snapshot_options(format!("ship_numbers/{name}"), &harness::snapshot_options());
        results.extend(h.take_snapshot_results());
    }
    drop(results);
}
