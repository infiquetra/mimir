//! Card #647 Intel suite: dedicated Intel view
//! structural contract at both viewports, Star Map
//! threat-pulse overlay plumbing, plus Linux pixel
//! goldens under `tests/snapshots/card_647/`.
//! The demo app has zero backends: rendering proves the
//! derived-records-only offline contract (no network, no
//! disk) by construction.

use std::collections::HashMap;

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;
use mimir::starmap::graph::{SystemNode, UniverseGraph};
use mimir::starmap::HeatmapMode;
use mimir::ui::canvases::star_map_wgpu::build_star_instances;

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
fn intel_view_structural_at_both_viewports() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Intel);
        harness::assert_structural(&harness, View::Intel, size);
        let texts = accesskit_texts(&harness);
        for expected in [
            "Threat pulses",
            "Threat pulses info",
            "Live intel feed info",
            "Avoid threatened systems when routing",
            "Live intel feed",
            "All channels",
            "Demo Intel",
            "Ahbazon",
            "Tama",
            "Jita",
            "Machariel + Lachesis",
            "Sabre",
            "Hykkota gate",
            "3 reported",
            "Gatecamp",
            "Campaign pulse",
            "80% contested",
            "Heydieles",
            "Smartbomb",
            "Dictor",
        ] {
            assert!(
                any_contains(&texts, expected),
                "intel view missing {expected:?} at {size:?}; texts: {texts:?}"
            );
        }
        assert!(
            any_contains(&texts, "systems tracked"),
            "intel header missing at {size:?}; texts: {texts:?}"
        );
        assert!(
            any_contains(&texts, "4m ago"),
            "Ahbazon age should derive from pinned demo clock at {size:?}; texts: {texts:?}"
        );
        assert!(
            any_contains(&texts, "2m ago"),
            "Jita age should derive from pinned demo clock at {size:?}; texts: {texts:?}"
        );
        let demo_status = "Demo mode: kills lookups off (no network).";
        assert!(!any_contains(&texts, demo_status));
        assert!(!any_contains(&texts, "Pulses fade over 30 minutes"));
        let pane = harness.get_by_role_and_label(egui::Role::Group, "Intel pane");
        let threat_help = pane.get_by_label("Threat pulses info");
        let feed_help = pane.get_by_label("Live intel feed info");
        assert!(
            (threat_help.rect().right() - feed_help.rect().right()).abs() <= 1.0,
            "both card headers align on the right edge at {size:?}"
        );
        threat_help.click();
        harness.run_steps(2);
        let threat_details = accesskit_texts(&harness);
        for explanation in [
            "Critical (75%+)",
            "Elevated (45%+)",
            "Watch (20%+)",
            "chat stays on this machine",
        ] {
            assert!(any_contains(&threat_details, explanation));
        }
        harness.get_by_label("Live intel feed info").click();
        harness.run_steps(2);
        assert!(any_contains(&accesskit_texts(&harness), demo_status));
        assert!(
            !harness.state().state.intel.avoid_threatened,
            "avoid threatened systems must default off"
        );
        assert!(
            !harness.state().state.intel_kills_in_flight,
            "demo opening must never mark a kills lookup in flight"
        );
        let now = harness.state().state.now_utc().timestamp();
        let threats = harness.state().state.intel.threat_map(now);
        assert!(threats.contains_key(&30_005_196), "missing Ahbazon threat");
        assert!(threats.contains_key(&30_002_813), "missing Tama threat");
        assert!(
            threats
                .get(&30_000_142)
                .copied()
                .is_none_or(|score| score <= 0.0),
            "Jita clear report must not carry positive threat"
        );
    }
}

#[test]
fn star_map_threat_overlay_consumes_derived_score_and_grows_billboard() {
    let graph = UniverseGraph::from_parts(
        vec![SystemNode {
            system_id: 30000142,
            name: "Jita".to_string(),
            region_id: 10000002,
            security: 0.9,
            position_m: [0.0, 0.0, 0.0],
        }],
        Vec::new(),
    );
    let baseline = build_star_instances(&graph, HeatmapMode::Security, Some(0), None, None)[0];
    assert_eq!(baseline.threat, 0.0);

    let threats = HashMap::from([(30000142, 0.9)]);
    let threatened =
        build_star_instances(&graph, HeatmapMode::Security, Some(0), None, Some(&threats))[0];
    assert_eq!(threatened.threat, 0.9);
    assert!(
        threatened.size_px > baseline.size_px,
        "threat boost did not grow billboard: baseline {} threatened {}",
        baseline.size_px,
        threatened.size_px
    );
}

/// Pixel goldens anchored on Linux: the dedicated Intel
/// pane at both viewports.
#[cfg(target_os = "linux")]
#[test]
fn card_647_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_647 pixel snapshots") {
        return;
    }
    harness::warm_dogma();
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Intel);
        harness::assert_structural(&harness, View::Intel, size);
        harness.snapshot_options(
            format!("card_647/intel_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
