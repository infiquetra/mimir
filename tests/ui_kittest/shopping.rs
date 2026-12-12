use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::state::{
    AppState, CharacterOrdersData, LoadState, MarketData, MarketSelection, PublicOrdersData,
};
use mimir::esi::models::RegionalOrder;
use mimir::names::{FittingTypes, NameResolver};
use mimir::pantry::{indexer::PantryItem, PantrySnapshot};

fn shopping(incomplete: bool, size: (f32, f32)) -> Harness<'static, AppState> {
    let mut resolver = NameResolver::new();
    resolver.insert(10, "Blue station".into());
    let types = FittingTypes::shared_bundled().unwrap();
    let mut state = AppState::new(true);
    let mut orders = Vec::new();
    for (is_buy_order, price) in [(true, 4.0), (false, 5.0)] {
        orders.push(RegionalOrder {
            type_id: 34,
            location_id: 10,
            is_buy_order,
            price,
            volume_remain: if incomplete { 30 } else { 300 },
            ..Default::default()
        });
    }
    let data = MarketData {
        selection: MarketSelection {
            type_id: 34,
            type_name: "Tritanium".into(),
            region_id: state.market_region_id,
            character_id: None,
        },
        public_orders: Ok(PublicOrdersData {
            orders,
            truncated: false,
        }),
        history: Ok(vec![]),
        character_orders: Ok(CharacterOrdersData::default()),
    };
    state.shopping.record_book(&data, state.now_utc());
    state.pantry = LoadState::Ready(PantrySnapshot::new(
        vec![
            PantryItem {
                type_id: 34,
                location_id: 10,
                quantity: 40,
                ..Default::default()
            },
            PantryItem {
                type_id: 34,
                location_id: 20,
                quantity: 500,
                ..Default::default()
            },
        ],
        vec![],
    ));
    state.shopping.draft = "Tritanium\t100\nTritanium\t20".into();
    if incomplete {
        state
            .shopping
            .draft
            .push_str("\nUnknown mineral\t5\nPyerite\t50\nTritanium\t-1");
    }
    state.shopping.preview_input(&resolver, &types);
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| mimir::ui::market::show_shopping(ui, state, &resolver, &types),
            state,
        )
}

#[test]
fn shopping_interchange_labels_and_approval() {
    for incomplete in [true, false] {
        let mut h = shopping(incomplete, (1280.0, 800.0));
        h.run_steps(2);
        for label in [
            "Shopping preview",
            "Market station",
            "Merged",
            "Approve shortage",
        ] {
            h.get_by_label(label);
        }
        if incomplete {
            h.get_by_label("Unresolved");
            h.get_by_label("Partial quote");
            h.get_by_label("No quote");
            h.get_by_label("130 units · 1.30 m³");
            h.get_by_label("Approve shortage").click();
            h.run_steps(2);
            assert!(h.query_by_label("Copy CSV").is_none());
            h.get_by_label("Exclude ignored and unresolved rows")
                .click();
            h.run_steps(2);
            h.get_by_label("Approve shortage").click();
            h.run_steps(2);
            h.get_by_label("Copy CSV");
        } else {
            h.get_by_label("80 units · 0.80 m³");
            h.get_by_label("Accepted");
            h.get_by_label("Complete quote");
            h.get_by_label("Approve shortage").click();
            h.run_steps(2);
            h.get_by_label("Copy Multibuy");
            h.get_by_label("Copy TSV");
            h.get_by_label("Copy CSV");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shopping_interchange_preview_snapshots() {
    if !harness::adapter_available_or_skip("Shopping preview snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, incomplete) in [("complete", false), ("incomplete", true)] {
        for size in harness::VIEWPORTS {
            let mut h = shopping(incomplete, size);
            h.run_steps(2);
            h.snapshot_options(
                format!("card_700/{name}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
