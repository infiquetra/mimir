use crate::harness;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use mimir::esi::models::RegionalOrder;

fn bookmap(quantity: i64, size: (f32, f32)) -> Harness<'static, ()> {
    let orders = [
        (10.0, 2, false),
        (15.0, 3, false),
        (9.0, 4, true),
        (8.0, 12, true),
    ]
    .map(|(price, volume_remain, is_buy_order)| RegionalOrder {
        type_id: 34,
        location_id: 60_003_760,
        price,
        volume_remain,
        is_buy_order,
        ..Default::default()
    });
    Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui(move |ui| {
            mimir::ui::bookmap::show(ui, "Tritanium", &orders, 60_003_760, 34, quantity);
        })
}

#[test]
fn plan_quote_basket_bookmap_labels_show_complete_fill_and_shortfall() {
    for size in harness::VIEWPORTS {
        for quantity in [5, 6] {
            let mut h = bookmap(quantity, size);
            h.run_steps(2);
            for label in [
                "Bookmap · Tritanium",
                "Tritanium order depth chart",
                "Buy from asks",
                "Sell to bids",
                "Average 13.00 ISK · 30.00% slippage vs best ask",
            ] {
                h.get_by_label(label);
            }
            if quantity == 5 {
                h.get_by_label("65.00 ISK total");
                assert!(h.query_by_label("1 unit unfilled").is_none());
            } else {
                h.get_by_label("65.00 ISK filled subtotal");
                h.get_by_label("1 unit unfilled");
            }
            harness::check_paint_bounds(&h.output().shapes, size).unwrap();
            for text in harness::painter_texts(&h.output().shapes) {
                assert!(!harness::contains_raw_eve_id(&text));
            }
            for node in h.root().children_recursive() {
                let ak = node.accesskit_node();
                for text in [ak.label(), ak.value()].into_iter().flatten() {
                    assert!(!harness::contains_raw_eve_id(&text));
                }
            }
        }
    }
}

#[test]
fn plan_quote_basket_bookmap_keyboard_inspects_price_levels() {
    let mut h = bookmap(5, harness::VIEWPORTS[0]);
    h.key_press(egui::Key::Tab);
    h.run_steps(2);
    assert!(h.get_by_label("Tritanium order depth chart").is_focused());
    h.get_by_label("Bid 8.00 ISK · 12 at price · 16 cumulative");
    h.key_press(egui::Key::ArrowRight);
    h.run_steps(2);
    h.get_by_label("Bid 9.00 ISK · 4 at price · 4 cumulative");
}

#[cfg(target_os = "linux")]
#[test]
fn plan_quote_basket_bookmap_snapshots() {
    if !harness::adapter_available_or_skip("Bookmap snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (name, quantity) in [("complete", 5), ("shortfall", 6)] {
        for size in harness::VIEWPORTS {
            let mut h = bookmap(quantity, size);
            h.run_steps(2);
            h.snapshot_options(
                format!(
                    "card_684/bookmap_{name}_{}x{}",
                    size.0 as u32, size.1 as u32
                ),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
