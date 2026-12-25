//! Card #646 exploration suite: structural contract for
//! the Exploration view including the real-edge Wormhole
//! Subway Chain Strip (ordered chain nodes with weather
//! badges, mass state, and EOL "<4h" markers), plus Linux
//! pixel goldens under `tests/snapshots/card_646/`.

use mimir::app::state::View;

use crate::harness;

use egui_kittest::kittest::Queryable;
use mimir::app::shell::MimirApp;

fn unsigned_route(
    view: View,
    destination: &str,
    size: (f32, f32),
) -> egui_kittest::Harness<'static, MimirApp> {
    let mut app = MimirApp::new(false, Default::default(), None, None);
    app.state.exploration_route_origin = "Jita".into();
    app.state.exploration_route_destination = destination.into();
    // Trip odds change with the time of day, so "Now" would draw
    // different numbers depending on when the test runs.
    app.state.trip_risk.depart_hour = Some(22);
    let mut h = harness::shell_harness(app, size);
    harness::show_view(&mut h, view);
    if view == View::StarMap {
        h.get_by_label("Gate route").click();
        h.run_steps(3);
    }
    h.get_by_label("Find route").click();
    h.run_steps(4);
    h
}

#[test]
fn offline_gate_route_names_source_and_disconnection_in_both_views() {
    for view in [View::Exploration, View::StarMap] {
        for size in harness::VIEWPORTS {
            let mut h = unsigned_route(view, "Perimeter", size);
            harness::assert_structural(&h, view, size);
            assert!(!h.state().state.scout.enabled);
            assert!(h.state().state.exploration_snapshot.is_none());
            for label in [
                "Use EVE-Scout public connections",
                "Bundled gates",
                "Shortest",
                "Safest",
                "Jita · Origin",
                "Perimeter · Stargate",
                "Copy route",
            ] {
                assert!(
                    h.query_all_by_label(label).next().is_some(),
                    "{view:?} missing {label}"
                );
            }
            h.get_by_label("Copy route").click();
            h.step();
            assert!(h.output().platform_output.commands.iter().any(|command| {
                matches!(command, egui::OutputCommand::CopyText(text) if text == "Jita\nPerimeter")
            }));
            let h = unsigned_route(view, "Sentinel MZ", size);
            assert!(h
                .query_by_label("No path through known connections with these filters")
                .is_some());
            assert!(h.query_by_label("Copy route").is_none());
            assert!(h.state().state.exploration_route_result.is_none());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn offline_gate_route_ready_and_disconnected_snapshots() {
    if !harness::adapter_available_or_skip("Offline routing") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (case, destination) in [("connected", "Perimeter"), ("disconnected", "Sentinel MZ")] {
        for size in harness::VIEWPORTS {
            let mut h = unsigned_route(View::Exploration, destination, size);
            h.snapshot_options(
                format!("card_685/{case}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}

#[cfg(target_os = "linux")]
#[test]
fn trip_risk_routes_snapshots() {
    if !harness::adapter_available_or_skip("Trip risk") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut h = unsigned_route(View::Exploration, "Amarr", size);
        harness::assert_structural(&h, View::Exploration, size);
        h.snapshot_options(
            format!("trip_risk/routes_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        results.extend(h.take_snapshot_results());
    }
    drop(results);
}

#[test]
fn exploration_structural_contract_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Exploration);
        harness::assert_structural(&harness, View::Exploration, size);
        // Subway strip node cards actually paint: class
        // labels for several wormhole classes present.
        let texts = harness::painter_texts(&harness.output().shapes);
        for class in ["C1", "C3", "C6"] {
            assert!(
                texts.iter().any(|t| t == class),
                "subway class {class} missing at {size:?}"
            );
        }
        assert!(
            texts.iter().any(|t| t.contains("Wormhole subway chain")),
            "subway strip heading missing at {size:?}"
        );
        // AC4: the demo chain carries an under-4h edge, so
        // the EOL marker must render (dashed connector is
        // pixel-level; the text marker is the paint proof).
        assert!(
            texts.iter().any(|t| t.contains("EOL <4h")),
            "EOL <4h marker missing at {size:?}: {texts:?}"
        );
        // R10 mass dimension: a public leg renders the "Mass
        // not reported" state (elided to "Mass not..." at the
        // narrow pane pitch) and known-mass legs render their
        // grouped kg figure (likewise elided when narrow).
        assert!(
            texts.iter().any(|t| t.contains("Mass not")),
            "Mass not reported label missing at {size:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("375,000")),
            "known mass label missing at {size:?}"
        );
        // Weather badge on chain nodes.
        assert!(
            texts.iter().any(|t| {
                t.contains("effect")
                    || t.contains("Pulsar")
                    || t.contains("Magnetar")
                    || t.contains("Cataclysmic")
                    || t.contains("Black Hole")
                    || t.contains("Red Giant")
                    || t.contains("Wolf-Rayet")
            }),
            "weather badge missing at {size:?}"
        );
    }
}

/// Pixel goldens anchored on Linux, one per viewport.
#[cfg(target_os = "linux")]
#[test]
fn card_646_exploration_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_646 exploration pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Exploration);
        harness::assert_structural(&harness, View::Exploration, size);
        let name = harness::snapshot_name("card_646", View::Exploration, size);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
