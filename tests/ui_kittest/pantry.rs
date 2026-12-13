//! Card #642 Pantry suite: structural AccessKit/bounds/
//! raw-id contract for the Pantry view (virtualized
//! stockpile table and assembly planner) at both
//! viewports, plus Linux pixel goldens under
//! `tests/snapshots/card_642/`.

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;

use crate::harness;

fn assembly(conflict: bool) -> mimir::MimirApp {
    use mimir::app::state::LoadState;
    use mimir::esi::models::{CharacterFitting, FittingItem};
    use mimir::pantry::{indexer::PantryItem, PantrySnapshot};
    let mut app = harness::demo_app();
    let state = &mut app.state;
    let pilot = state.active_character_id.unwrap();
    let now = state.now_utc().timestamp();
    let local = 60003760;
    let remote = 60011866;
    let stock = |quantity| {
        let mut snapshot = PantrySnapshot::new(
            [
                (1, 587, local, 3),
                (2, 34, local, quantity),
                (3, 34, remote, 2),
            ]
            .into_iter()
            .map(|(item_id, type_id, location_id, quantity)| PantryItem {
                character_id: pilot,
                item_id,
                type_id,
                quantity,
                location_id,
                location_flag: "Hangar".into(),
                location_type: "station".into(),
                ..Default::default()
            })
            .collect(),
            vec![],
        );
        snapshot.observed.insert(pilot, now);
        snapshot
    };
    let fit = CharacterFitting {
        name: "Supply run".into(),
        ship_type_id: 587,
        items: vec![FittingItem {
            type_id: 34,
            quantity: 2,
            ..Default::default()
        }],
        ..Default::default()
    };
    state.plan_fitting(&fit, None);
    state.station.draft.plan.copies = 3;
    state.station.draft.plan.destination = local;
    state.pantry = LoadState::Ready(stock(6));
    if conflict {
        state.apply_station_action(
            mimir::app::station::StationAction::Reserve,
            &app.resolver,
            None,
        );
        assert_eq!(state.station_ledger.as_ref().unwrap().len(), 1);
        state.pantry = LoadState::Ready(stock(3));
    }
    app
}

#[test]
fn station_readiness_accessible_success_and_conflict() {
    for size in harness::VIEWPORTS {
        for conflict in [false, true] {
            let mut h = harness::shell_harness(assembly(conflict), size);
            harness::show_view(&mut h, View::Pantry);
            harness::assert_structural(&h, View::Pantry, size);
            let pane = h.get_by_role_and_label(egui::Role::Group, "Pantry pane");
            if conflict {
                pane.get_by_label("Stock conflict");
                pane.get_by_label("Reconcile");
                pane.get_by_label("Release");
                pane.get_by_label("Move 2 Tritanium");
                assert!(pane.query_by_label("Copy Multibuy block").is_none());
                assert!(pane.query_by_label("3 of 3 ready here").is_none());
                pane.get_by_label("Reserved for this plan · 6");
                pane.get_by_label("Reconcile").click();
                h.run_steps(3);
                h.get_by_label("Copy Multibuy block").click();
                h.step();
                assert!(h.output().platform_output.commands.iter().any(|command| {
                    matches!(command, egui::OutputCommand::CopyText(text) if text == "Tritanium x3")
                }));
                h.get_by_label("Move 2 Tritanium").click();
                h.run_steps(2);
                h.get_by_label("1 missing");
                h.get_by_label("Copy Multibuy block").click();
                h.step();
                assert!(h.output().platform_output.commands.iter().any(|command| {
                    matches!(command, egui::OutputCommand::CopyText(text) if text == "Tritanium x1")
                }));
            } else {
                pane.get_by_label("3 of 3 ready here");
                pane.get_by_label("Reserve parts").click();
                h.run_steps(2);
                assert_eq!(h.state().state.station_ledger.as_ref().unwrap().len(), 1);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn station_readiness_pixel_snapshots() {
    if !harness::adapter_available_or_skip("station readiness") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        for (conflict, status) in [(true, "conflict"), (false, "ready")] {
            let mut h = harness::shell_harness(assembly(conflict), size);
            harness::show_view(&mut h, View::Pantry);
            let name = harness::snapshot_name(&format!("card_682/{status}"), View::Pantry, size);
            h.snapshot_options(name, &harness::snapshot_options());
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}

#[test]
fn station_readiness_requires_explicit_fit_and_destination() {
    let mut h = harness::shell_harness(harness::demo_app(), harness::VIEWPORTS[0]);
    harness::show_view(&mut h, View::Pantry);
    let pane = h.get_by_role_and_label(egui::Role::Group, "Pantry pane");
    pane.get_by_label("Choose fit");
    pane.get_by_label("Choose station");
    assert!(pane.query_by_label("Copy Multibuy block").is_none());
}

#[test]
fn pantry_structural_contract_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Pantry);
        harness::assert_structural(&harness, View::Pantry, size);
        // The readiness surface must actually render in
        // demo mode (seeded characters + fittings), not an
        // empty shell: the readiness card title or its
        // buildable count is present in painter text. (The
        // bare word "Pantry" is not accepted: the heading and
        // navigation rail always contain it, so it could
        // never fail.)
        let texts = harness::painter_texts(&harness.output().shapes);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Fit readiness") || t.contains("buildable")),
            "pantry readiness surface missing at {size:?}: {texts:?}"
        );
        let pane = harness.get_by_role_and_label(egui::Role::Group, "Pantry pane");
        let header = pane.get_by_label("Quantity").rect();
        let quantity = pane.get_by_label("25,000").rect();
        let cell = harness
            .output()
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text)
                    if text.galley.text() == "25,000"
                        && shape.clip_rect.contains(quantity.center()) =>
                {
                    Some(shape.clip_rect)
                }
                _ => None,
            })
            .expect("quantity rendered in its stockpile cell");
        assert!(
            quantity.right() <= cell.right() - 5.0
                && (quantity.right() - header.right()).abs() <= 1.0,
            "quantity {quantity:?} should align with header {header:?} inside cell {cell:?}"
        );
    }
}

/// Pixel goldens anchored on Linux, one per viewport.
#[cfg(target_os = "linux")]
#[test]
fn card_642_pantry_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_642 pantry pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Pantry);
        harness::assert_structural(&harness, View::Pantry, size);
        let name = harness::snapshot_name("card_642", View::Pantry, size);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
