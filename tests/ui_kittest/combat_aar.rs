//! Card #641 Combat AAR suite: structural contract for
//! the Combat AAR view at both viewports (offline Damage
//! tab, synchronized timeline, fit-comparison BOM, and AI
//! coaching panel), demo-encounter text assertions, plus
//! Linux pixel goldens under `tests/snapshots/card_641/`.
//! The demo app has zero backends: rendering proves the
//! offline contract (no network, no disk) by construction.

use mimir::app::state::{AarTab, View};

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

fn show_tab(harness: &mut egui_kittest::Harness<'_, mimir::MimirApp>, tab: AarTab) {
    harness.state_mut().state.combat_aar.tab = tab;
    harness::show_view(harness, View::CombatAar);
}

#[test]
fn combat_aar_damage_tab_structural_at_both_viewports() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::CombatAar);
        harness::assert_structural(&harness, View::CombatAar, size);
        let texts = accesskit_texts(&harness);
        for expected in [
            "Incoming damage",
            "Outgoing damage",
            "Evidence completeness",
            "Attackers",
            "Artem S3",
            "Kite Mondeo",
            "Confirmed",
            "Probable",
            "NPC damage",
        ] {
            assert!(
                any_contains(&texts, expected),
                "damage tab missing {expected:?} at {size:?}; texts: {texts:?}"
            );
        }
    }
}

#[test]
fn combat_aar_timeline_and_panels_render_offline() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);

        show_tab(&mut harness, AarTab::Timeline);
        harness::assert_structural(&harness, View::CombatAar, size);
        let texts = accesskit_texts(&harness);
        for expected in [
            "Incoming DPS (5s average)",
            "Outgoing DPS (5s average)",
            "Capacitor (%)",
            "Range (km)",
            "Range pin:",
            "Polar envelope at scrub range",
        ] {
            assert!(
                any_contains(&texts, expected),
                "timeline tab missing {expected:?} at {size:?}"
            );
        }
        // The polar input must actually resolve from the
        // demo baseline fit (CPU fallback path), not fall
        // back to the unavailable note.
        assert!(
            !any_contains(&texts, "Polar envelope needs a baseline fit"),
            "polar envelope failed to resolve at {size:?}"
        );

        show_tab(&mut harness, AarTab::FitComparison);
        harness::assert_structural(&harness, View::CombatAar, size);
        let texts = accesskit_texts(&harness);
        for expected in ["Comparison sources", "Baseline:", "Candidate:", "BOM mode:"] {
            assert!(
                any_contains(&texts, expected),
                "fit tab missing {expected:?} at {size:?}"
            );
        }

        show_tab(&mut harness, AarTab::Coaching);
        harness::assert_structural(&harness, View::CombatAar, size);
        let texts = accesskit_texts(&harness);
        for expected in ["AI provider", "Provider status:", "Generate coaching"] {
            assert!(
                any_contains(&texts, expected),
                "coaching tab missing {expected:?} at {size:?}"
            );
        }
        // Demo hard-off: the offline note renders and the
        // app state proves nothing was requested or sent.
        assert!(
            any_contains(&texts, "explicit only"),
            "coaching tab missing explicit-CTA note at {size:?}"
        );
        assert!(!harness.state().state.combat_aar.ai_generate_requested);
        assert!(!harness.state().state.combat_aar.ai_in_flight);
    }
}

/// Pixel goldens anchored on Linux: the Damage tab (the
/// view's landing state) and the Timeline tab (plots +
/// polar CPU fallback) at both viewports.
#[cfg(target_os = "linux")]
#[test]
fn card_641_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_641 pixel snapshots") {
        return;
    }
    harness::warm_dogma();
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::CombatAar);
        harness::assert_structural(&harness, View::CombatAar, size);
        harness.snapshot_options(
            format!("card_641/damage_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        show_tab(&mut harness, AarTab::Timeline);
        harness::assert_structural(&harness, View::CombatAar, size);
        harness.snapshot_options(
            format!("card_641/timeline_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
