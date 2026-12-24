use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{
    app::state::View,
    esi::{endpoints::basket::Book, models::RegionalOrder},
    industry_dag::make_vs_buy::{adjusted_requirements, basket::Snapshot},
    MimirApp,
};

fn basket(short: bool, size: (f32, f32)) -> Harness<'static, MimirApp> {
    let mut app = harness::demo_app();
    let state = &mut app.state;
    let now = state.now_utc().timestamp();
    let destination = state.basket.hub.destination;
    let reference = mimir::names::industry_ref::IndustryRef::load_bundled().unwrap();
    let tree = mimir::production_chain::build_chain(&reference, 17404, 1).unwrap();
    let requirements = adjusted_requirements(&reference, &tree, &Default::default(), &|_| {
        Default::default()
    })
    .unwrap();
    let books = requirements
        .quantities
        .keys()
        .map(|&id| {
            let orders = [false, true]
                .into_iter()
                .map(|buy| RegionalOrder {
                    type_id: id,
                    location_id: destination.station,
                    is_buy_order: buy,
                    price: match (id == tree.type_id, buy) {
                        (true, true) => 95000.,
                        (true, false) => 100000.,
                        (false, true) => 8.,
                        (false, false) => 10.,
                    },
                    volume_remain: if short && id == 34 && !buy { 1 } else { 5000 },
                    min_volume: 1,
                    ..Default::default()
                })
                .collect();
            (
                id,
                Book {
                    orders,
                    observed_at: now - 60,
                    expires_at: now + 240,
                    pages: 2,
                    expected: 2,
                    issue: None,
                },
            )
        })
        .collect();
    state.basket.snapshot = Some(std::sync::Arc::new(Snapshot { destination, books }));
    state.basket.drill = Some(34);
    let mut h = harness::shell_harness(app, size);
    harness::show_view(&mut h, View::Industry);
    h.get_by_label("Price basket").click();
    h.run_steps(5);
    h
}

#[test]
fn plan_quote_basket_market_drill_down_and_manual_skill_override() {
    let size = harness::VIEWPORTS[1];
    let mut h = basket(false, size);
    h.state_mut().state.skills = Default::default();
    h.run_steps(2);
    h.get_by_label("Comparison incomplete");
    h.get_by_label("Fees and assumptions").click();
    h.run_steps(5);
    // Job fees start at the NPC station tax, with no structure bonus.
    for (label, value) in [
        ("Facility tax (%)", "0.25"),
        ("Structure job cost bonus (%)", "0"),
    ] {
        let input = h.get_by_role_and_label(egui::accesskit::Role::TextInput, label);
        assert_eq!(input.value().as_deref(), Some(value), "{label}");
    }
    h.get_by_label("Override skill levels").click();
    h.run_steps(3);
    h.get_by_label("Lower cost · Build");
    harness::assert_structural(&h, View::Industry, size);
    harness::show_view(&mut h, View::Market);
    h.get_by_label("Order depth · Bookmap").click();
    h.run_steps(5);
    h.get_by_label("Bookmap · Tritanium");
    h.get_by_label("Tritanium order depth chart");
    assert!(!h.state().state.basket.loading());
    harness::assert_structural(&h, View::Market, size);
}

#[test]
fn plan_quote_basket_industry_complete_partial_and_market_independence() {
    for size in harness::VIEWPORTS {
        for short in [false, true] {
            let mut h = basket(short, size);
            harness::assert_structural(&h, View::Industry, size);
            h.get_by_label("Build basket");
            h.get_by_label("Bookmap · Tritanium");
            if short {
                h.get_by_label("Comparison incomplete");
                h.get_by_label("Ask shortfall");
                assert!(h.query_by_label("Lower cost · Build").is_none());
            } else {
                h.get_by_label("Lower cost · Build");
                let before = harness::painter_texts(&h.output().shapes);
                h.state_mut().state.market = Default::default();
                h.state_mut().state.market_selected_type_id = Some(35);
                h.state_mut().state.market_region_id = 10000043;
                h.run_steps(3);
                let after = harness::painter_texts(&h.output().shapes);
                for text in before
                    .iter()
                    .filter(|s| s.contains("ISK") || s.contains("Lower cost"))
                {
                    assert!(after.contains(text), "Market selection changed {text}");
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn plan_quote_basket_industry_snapshots() {
    if !harness::adapter_available_or_skip("Basket snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, short) in [("priced", false), ("incomplete", true)] {
        let mut h = basket(short, (1440., 900.));
        h.snapshot_options(
            format!("card_684/basket_{name}_1440x900"),
            &harness::snapshot_options(),
        );
        results.extend(h.take_snapshot_results());
    }
    drop(results);
}
