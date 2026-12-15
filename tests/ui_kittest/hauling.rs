//! Card #695 haul plan: AccessKit contracts for the feasible, blocked
//! and not-confirmed states of the panel, the two ways into it, and
//! Linux pixel goldens under `tests/snapshots/card_695/`. Fixtures use
//! the bundled universe and item catalogue with the pinned demo clock.

use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::{
    app::{
        hauling::{refresh, CourierTerms, GoodsRow, Source, World},
        state::{AppState, View},
    },
    names::{FittingTypes, NameResolver},
    starmap::{StarPicker, UniverseGraph},
};

const JITA: i64 = 60003760;
const AMARR: i64 = 60011866;
const KEEP: i64 = 1_030_000_000_777;
const KEEP_NAME: &str = "Perimeter - Tranquility Trading Tower";
/// Damage Control II: 5 m3 a unit.
const PARTS: i64 = 2048;

fn names() -> NameResolver {
    let mut names = NameResolver::new();
    for (id, name, category) in [
        (
            JITA,
            "Jita IV - Moon 4 - Caldari Navy Assembly Plant",
            "station",
        ),
        (
            AMARR,
            "Amarr VIII (Oris) - Emperor Family Academy",
            "station",
        ),
        (KEEP, KEEP_NAME, "structure"),
    ] {
        names.insert_with_category(id, name.into(), category.into());
    }
    names
}

/// The panel alone, kept current each frame the way the shell does it.
fn panel(size: (f32, f32), state: AppState) -> Harness<'static, AppState> {
    let names = names();
    let graph = UniverseGraph::shared_bundled().unwrap();
    let types = FittingTypes::shared_bundled().unwrap();
    let picker = StarPicker::shared_bundled().unwrap();
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| {
                let world = World {
                    graph: &graph,
                    names: &names,
                    types: &types,
                    picker: Some(&picker),
                };
                refresh(state, &world);
                mimir::ui::starmap::show_haul_plan(ui, state);
            },
            state,
        )
}

/// 24 parts of 5 m3 from Amarr to Jita in a 70 m3 hold: 120 m3, two
/// trips.
fn goods() -> AppState {
    let mut state = AppState::new(true);
    state.hauling.open_moves(
        JITA,
        [GoodsRow {
            kind: PARTS,
            units: 24,
            station: AMARR,
        }],
    );
    state.hauling.cargo_m3 = 70.0;
    state.hauling.mass_kg = 13_000_000;
    state
}

/// One sealed 120 m3 package for the same 70 m3 hold.
fn sealed() -> AppState {
    let mut state = goods();
    state.hauling.source = Source::Courier;
    state.hauling.courier = CourierTerms {
        pickup: AMARR,
        volume_m3: 120.0,
        collateral: 500_000_000.0,
        reward: 12_000_000.0,
        hours: 72.0,
    };
    state
}

fn copied(h: &Harness<'_, AppState>) -> Option<String> {
    h.output()
        .platform_output
        .commands
        .iter()
        .find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
}

fn assert_clean(h: &Harness<'_, AppState>, size: (f32, f32)) {
    harness::check_paint_bounds(&h.output().shapes, size).unwrap();
    for text in harness::painter_texts(&h.output().shapes) {
        assert!(!harness::contains_raw_eve_id(&text), "raw id in {text:?}");
        for id in ["60003760", "60011866", "1030000000777", "30000142"] {
            assert!(!text.contains(id), "identifier in {text:?}");
        }
    }
}

#[test]
fn hauling_feasible_plan_lists_trips_loads_and_copies_the_itinerary() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size, goods());
        h.run_steps(2);
        for label in [
            "Haul plan",
            "Feasible · 2 trips",
            "24 × Damage Control II",
            "Trip 1 of 2 · 70 m³",
            "Trip 2 of 2 · 50 m³",
            "14 × Damage Control II",
            "10 × Damage Control II",
            "1. Start at Amarr VIII (Oris) - Emperor Family Academy",
            "1. Fly empty to Amarr VIII (Oris) - Emperor Family Academy",
            "2. Deliver to Jita IV - Moon 4 - Caldari Navy Assembly Plant",
            "Haul or buy locally",
            "No comparison · no local price",
            "Trips",
            "Haul plan assumptions info",
        ] {
            assert!(
                h.query_all_by_label(label).next().is_some(),
                "missing {label:?}"
            );
        }
        assert!(h.query_by_label("Blocked").is_none());
        assert_clean(&h, size);
        h.get_by_label("Copy itinerary").click();
        h.step();
        let text = copied(&h).unwrap();
        assert!(
            text.starts_with("Haul to Jita IV - Moon 4 - Caldari Navy Assembly Plant · 2 trips · ")
        );
        assert!(text.contains("\nTrip 2 of 2 · 50 m³\n"));
        h.get_by_label("Copy Multibuy list").click();
        h.step();
        assert_eq!(copied(&h).as_deref(), Some("Damage Control II x24"));
    }
}

#[test]
fn hauling_sealed_package_too_large_is_blocked_with_no_trips() {
    for size in harness::VIEWPORTS {
        let mut h = panel(size, sealed());
        h.run_steps(2);
        h.get_by_label("Blocked");
        h.get_by_label(
            "The sealed package is 120 m³ and the largest hold that can take it is 70 m³. A package cannot be split.",
        );
        // Nothing is worked out for a package that cannot be carried.
        assert!(h.query_by_label("Courier contract").is_none());
        assert!(h.query_by_label("Trip 1 of 1 · 120 m³").is_none());
        assert!(h.query_by_label("Trips").is_none());
        assert!(h.query_by_label("Feasible · 1 trip").is_none());
        assert!(h
            .get_by_label("Copy itinerary")
            .accesskit_node()
            .is_disabled());
        assert!(h.query_by_label("Copy Multibuy list").is_none());
        assert_clean(&h, size);
    }
    // A hold that takes it whole clears the block.
    let mut state = sealed();
    state.hauling.cargo_m3 = 150.0;
    let mut h = panel((1280., 800.), state);
    h.run_steps(2);
    h.get_by_label("Feasible · 1 trip");
    h.get_by_label("Trip 1 of 1 · 120 m³");
    h.get_by_label("Sealed courier package");
    h.get_by_label("Courier contract");
    // Collateral is set out apart from every cost.
    h.get_by_label("Collateral at risk");
    h.get_by_label("500,000,000.00 ISK");
    h.get_by_label(
        "Collateral is returned on delivery. It is at risk, not a cost, and is not subtracted.",
    );
}

#[test]
fn hauling_unverified_structure_needs_the_pilots_own_confirmation() {
    let mut state = goods();
    state.hauling.destination = KEEP;
    let mut h = panel((1280., 800.), state);
    h.run_steps(2);
    h.get_by_label("Not confirmed · 2 trips if docking works");
    h.get_by_label(
        "Docking access at Perimeter - Tranquility Trading Tower is not verified. Vardis cannot read a structure's access list.",
    );
    assert!(h.query_by_label("Feasible · 2 trips").is_none());
    assert_clean(&h, (1280., 800.));
    h.get_by_label("I can dock at Perimeter - Tranquility Trading Tower")
        .click();
    h.run_steps(3);
    assert!(h.state().hauling.docking.contains(&KEEP));
    h.get_by_label("Feasible · 2 trips · docking confirmed by you");
    // Taking the confirmation back takes the claim back.
    h.get_by_label("I can dock at Perimeter - Tranquility Trading Tower")
        .click();
    h.run_steps(3);
    h.get_by_label("Not confirmed · 2 trips if docking works");
}

#[test]
fn hauling_typed_prices_give_a_comparison_that_says_whose_figures_it_rests_on() {
    let mut state = goods();
    state.hauling.owned = false;
    state.hauling.pickup_price = 2_400_000.0;
    state.hauling.local_price = 2_500_000.0;
    state.hauling.hour_value = 60_000_000.0;
    let mut h = panel((1440., 900.), state);
    h.run_steps(2);
    // 100,000 ISK cheaper at the pickup, but two long trips of time.
    let headline = harness::painter_texts(&h.output().shapes)
        .into_iter()
        .find(|text| text.starts_with("Buying locally saves "))
        .expect("local buy wins");
    assert!(headline.ends_with(" ISK"));
    h.get_by_label("Local price is your own figure, not a market read.");
    h.get_by_label("Pickup cost is your own figure.");
    h.get_by_label("2,500,000.00 ISK");
    assert_clean(&h, (1440., 900.));
}

fn pantry_app() -> mimir::MimirApp {
    use mimir::app::state::LoadState;
    use mimir::esi::models::{CharacterFitting, FittingItem};
    use mimir::pantry::{indexer::PantryItem, PantrySnapshot};
    let mut app = harness::demo_app();
    let state = &mut app.state;
    let pilot = state.active_character_id.unwrap();
    let now = state.now_utc().timestamp();
    // Three hulls and three Tritanium at Jita, two more at Amarr, for a
    // plan that needs six.
    let mut stock = PantrySnapshot::new(
        [(1, 587, JITA, 3), (2, 34, JITA, 3), (3, 34, AMARR, 2)]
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
    stock.observed.insert(pilot, now);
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
    state.station.draft.plan.destination = JITA;
    state.pantry = LoadState::Ready(stock);
    app
}

#[test]
fn hauling_pantry_move_sheet_opens_the_plan_only_for_ticked_moves() {
    let mut h = harness::shell_harness(pantry_app(), (1440., 900.));
    harness::show_view(&mut h, View::Pantry);
    // Nothing ticked: the move sheet offers no haul plan.
    h.get_by_label("Move 2 Tritanium");
    assert!(h.query_by_label("Plan haul").is_none());
    h.get_by_label("Move 2 Tritanium").click();
    h.run_steps(2);
    h.get_by_label("Plan haul").click();
    h.run_steps(4);
    let state = &h.state().state;
    assert_eq!(state.view, View::StarMap);
    assert!(state.hauling.open && state.hauling.owned);
    assert_eq!(state.hauling.destination, JITA);
    h.get_by_label("Haul plan");
    h.get_by_label("2 × Tritanium");
    // No hold yet, so nothing is claimed.
    h.get_by_label("Blocked");
    h.get_by_label("Enter a hold size for the hauler.");
    // Choosing a hull fills its hold in and the plan follows.
    h.get_by_label("Hull").click();
    h.run_steps(2);
    h.get_by_label("Badger").click();
    h.run_steps(4);
    h.get_by_label("Feasible · 1 trip");
    h.get_by_label("Trip 1 of 1 · 0.02 m³");
    harness::assert_structural(&h, View::StarMap, (1440., 900.));
}

#[test]
fn hauling_star_map_menu_opens_the_plan_and_back_returns_to_the_map() {
    let mut h = harness::shell_harness(harness::demo_app(), (1280., 800.));
    harness::show_view(&mut h, View::StarMap);
    assert!(h.query_by_label("Haul plan").is_none());
    h.get_by_label("Demo").click();
    h.run_steps(2);
    h.get_by_label("Plan a haul").click();
    h.run_steps(3);
    h.get_by_label("Haul plan");
    h.get_by_label("Nothing to move yet.");
    h.get_by_label("Load example").click();
    h.run_steps(4);
    h.get_by_label("Feasible · 2 trips");
    h.get_by_label("1,200 × Damage Control II");
    harness::assert_structural(&h, View::StarMap, (1280., 800.));
    h.get_by_label("Clear plan").click();
    h.run_steps(3);
    h.get_by_label("Nothing to move yet.");
    h.get_by_label("Back to map").click();
    h.run_steps(3);
    assert!(h.query_by_label("Haul plan").is_none());
    assert!(!h.state().state.hauling.open);
}

/// Pixel goldens anchored on Linux: a feasible two-trip plan and a
/// blocked sealed package, at both viewports.
#[cfg(target_os = "linux")]
#[test]
fn hauling_card_695_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_695 haul plan snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        for (name, state) in [("feasible", goods()), ("blocked", sealed())] {
            let mut h = panel(size, state);
            h.run_steps(2);
            h.snapshot_options(
                format!("card_695/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
