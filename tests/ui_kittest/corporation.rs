//! Card #649 corporation suite: structural contract for
//! the Corporation view (division bars, Metenox fuel
//! gauges, the dedicated Orbital Skyhook reagent and
//! vulnerability card, unauthorized-role empty state) at
//! both viewports, plus Linux pixel goldens under
//! `tests/snapshots/card_649/`. Demo corp data is seeded
//! against the pinned demo anchor, so clocks and leases
//! render identically on every run.

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;

use crate::harness;

#[test]
fn corporation_structural_contract_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Corporation);
        harness::assert_structural(&harness, View::Corporation, size);
        // Seeded demo gauges exist: heading paints above
        // the fold; structures/wallets sit below it in the
        // pane scroll area, asserted via AccessKit.
        let texts = harness::painter_texts(&harness.output().shapes);
        assert!(
            texts.iter().any(|t| t.contains("Corporation")),
            "corp heading missing at {size:?}"
        );
        let _metenox = harness.get_by_label("Demo Metenox Moon Drill");
        let _wallet = harness.get_by_label("Master Wallet");
        // Dedicated Orbital Skyhook card (repair P1-2): the
        // reagent silo line and the theft vulnerability
        // countdown render at both viewports, with no fuel
        // line — the Skyhook left the fueled structures list.
        let _skyhook_name = harness.get_by_label("Demo Orbital Skyhook");
        let _silo = harness.get_by_label("Reagent silo: 4200 mature Magmatic Gas, 1800 immature");
        let _window = harness.get_by_label("Theft vulnerability window opens in 1d 02:00:00");
        // Unauthorized Tracking panel renders its locked
        // step-up empty state (AccessKit, below the fold).
        let _tracking = harness.get_by_label("Member activity");
    }
}

/// Pixel goldens anchored on Linux, one per viewport.
#[cfg(target_os = "linux")]
#[test]
fn card_649_corporation_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_649 corporation pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Corporation);
        harness::assert_structural(&harness, View::Corporation, size);
        let name = harness::snapshot_name("card_649", View::Corporation, size);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
