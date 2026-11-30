//! Card #642 Pantry suite: structural AccessKit/bounds/
//! raw-id contract for the Pantry view (virtualized
//! stockpile table + Fit-Readiness rings) at both
//! viewports, plus Linux pixel goldens under
//! `tests/snapshots/card_642/`.

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;

use crate::harness;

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
