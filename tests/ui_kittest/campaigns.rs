//! Card #650 campaigns suite: structural contract for
//! the Command Deck Campaigns card (with the heatmap
//! toggle surfaces proving clean rendering) at both
//! viewports, plus Linux pixel goldens under
//! `tests/snapshots/card_650/`.
//! The demo app has zero backends: rendering proves the
//! offline public-data contract (no network, no disk)
//! by construction.

use mimir::app::state::View;
use mimir::starmap::graph::HeatmapMode;

use crate::harness;

fn accesskit_texts(harness: &egui_kittest::Harness<'_, mimir::MimirApp>) -> Vec<String> {
    use egui_kittest::kittest::NodeT;
    let mut texts = Vec::new();
    for node in harness.root().children_recursive() {
        let ak = node.accesskit_node();
        if let Some(label) = ak.label() {
            texts.push(label);
        }
        if ak.role() == egui::accesskit::Role::Label {
            if let Some(value) = ak.value() {
                texts.push(value);
            }
        }
    }
    texts
}

fn any_contains(texts: &[String], needle: &str) -> bool {
    texts.iter().any(|text| text.contains(needle))
}

#[test]
fn campaign_command_deck_structural_at_both_viewports() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Dashboard);
        harness::assert_structural(&harness, View::Dashboard, size);
        let texts = accesskit_texts(&harness);
        for expected in [
            "Campaigns — Contested Frontlines",
            "In-Client Telemetry Only",
            "Legion Freelance jobs/standings and Fractured Skies progress are not exposed by ESI.",
        ] {
            assert!(
                any_contains(&texts, expected),
                "dashboard campaigns card missing {expected:?} at {size:?}"
            );
        }
        assert!(
            any_contains(&texts, "updated just now"),
            "pinned demo freshness age missing at {size:?}; texts: {texts:?}"
        );
        // Real demo frontline bars with resolved names
        // and percentages (P1-1): no bar may fall back
        // to the resolver's placeholder or a raw id.
        for expected in ["Tama", "Amamake", "Heydieles", "80%", "20%"] {
            assert!(
                any_contains(&texts, expected),
                "dashboard bar content {expected:?} missing at {size:?}"
            );
        }
        assert!(
            !any_contains(&texts, "Unknown Location"),
            "known systems must resolve offline at {size:?}; texts: {texts:?}"
        );
        assert!(
            !any_contains(&texts, "30002813"),
            "raw system id rendered at {size:?}"
        );
        assert!(
            !any_contains(&texts, "Awaiting campaign data"),
            "demo campaign snapshot should be visible at {size:?}"
        );
        // Demo hard-off: rendering requests nothing. Any
        // fetch flag would live in shell internals, so
        // assert the state side: snapshot present, no
        // fetch-originated error.
        assert!(harness.state().state.campaigns.snapshot.is_some());
        assert!(harness.state().state.campaigns.last_error.is_none());
    }
}

fn text_min_y(harness: &egui_kittest::Harness<'_, mimir::MimirApp>, needle: &str) -> Option<f32> {
    harness
        .output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) if text.galley.job.text.contains(needle) => Some(text.pos.y),
            _ => None,
        })
        .fold(None, |acc: Option<f32>, y| {
            Some(acc.map_or(y, |best| best.min(y)))
        })
}

#[test]
fn starmap_contested_layer_and_toolbar_fit_both_viewports() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness.state_mut().state.starmap.heatmap = HeatmapMode::Contested;
        harness::show_view(&mut harness, View::StarMap);
        harness::assert_structural(&harness, View::StarMap, size);
        let texts = accesskit_texts(&harness);
        assert!(
            any_contains(&texts, "Contested Frontlines"),
            "contested layer label missing at {size:?}"
        );
        // The 1280x800 regression (#650 P1-2): the intel
        // badge wrapped into a one-letter column and
        // pushed Find-system halfway down the window.
        // The canvas header must start near the toolbar.
        let find_y = text_min_y(&harness, "Find system")
            .expect("Find system label must render as painter text");
        assert!(
            find_y < 340.0,
            "Star Map canvas pushed below the fold at {size:?}: Find system at y={find_y}"
        );
    }
}

/// Pixel goldens anchored on Linux: Command Deck with
/// the campaigns card at both viewports.
#[cfg(target_os = "linux")]
#[test]
fn card_650_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_650 pixel snapshots") {
        return;
    }
    harness::warm_dogma();
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Dashboard);
        harness::assert_structural(&harness, View::Dashboard, size);
        harness.snapshot_options(
            format!("card_650/campaigns_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
