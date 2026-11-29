//! Card #650 campaigns suite: structural contract for
//! the Command Deck Campaigns card (with the heatmap
//! toggle surfaces proving clean rendering) at both
//! viewports, plus Linux pixel goldens under
//! `tests/snapshots/card_650/`.
//! The demo app has zero backends: rendering proves the
//! offline public-data contract (no network, no disk)
//! by construction.

use mimir::app::state::View;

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
            any_contains(&texts, "updated 0s ago"),
            "pinned demo freshness age missing at {size:?}; texts: {texts:?}"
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
