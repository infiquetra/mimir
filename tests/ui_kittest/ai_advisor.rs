//! Card #644 AI Pantry Advisor suite: the real
//! click -> Sankey-highlight path, the unconfigured
//! Settings CTA, and the offline demo Generate path,
//! plus Linux pixel goldens under
//! `tests/snapshots/card_644/`.

use std::sync::{Arc, Mutex};

use egui_kittest::kittest::Queryable;
use mimir::app::state::View;
use mimir::pantry::ai_advisor::{demo_report, PantryDagSnapshot, SnapshotEntry};
use mimir::MimirApp;

use crate::harness;

/// A grounded one-action report over a Tritanium deficit,
/// built through the same demo path (and hallucination
/// guard) the shell uses — never hand-forged state.
fn seeded_report() -> mimir::pantry::ai_advisor::AdvisorReport {
    let snapshot = PantryDagSnapshot {
        product_name: Some("Final Product".to_string()),
        entries: vec![SnapshotEntry {
            type_id: 34,
            item_name: "Tritanium".to_string(),
            tier: "Raw".to_string(),
            quantity_required: 1_000,
            quantity_supplied: 0,
            quantity_on_hand: 10,
            quantity_missing: 990,
            batch_value_isk: Some(4_950),
        }],
        edges: Vec::new(),
    };
    let report = demo_report(&snapshot);
    assert_eq!(report.actions.len(), 1, "fixture ranks the deficit");
    report
}

fn demo_app_with_report() -> MimirApp {
    let mut app = harness::demo_app();
    app.state.pantry_advisor.report = Some(seeded_report());
    app
}

#[test]
fn ai_advisor_click_highlights_bottleneck_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(demo_app_with_report(), size);
        harness::show_view(&mut harness, View::Pantry);
        harness::assert_structural(&harness, View::Pantry, size);

        // Real AccessKit click on the validated
        // recommendation button (names and counts only —
        // the label itself proves zero raw ids render).
        harness.get_by_label("Buy 990 x Tritanium").click();
        harness.run_steps(2);
        assert!(
            harness
                .state()
                .state
                .pantry_advisor
                .highlighted_type_ids
                .contains(&34),
            "clicking the recommendation must highlight its bottleneck node at {size:?}"
        );
        harness::assert_structural(&harness, View::Pantry, size);

        // The Industry surface shows the same advisor card
        // (its Sankey canvas consumes the highlight set).
        harness::show_view(&mut harness, View::Industry);
        harness::assert_structural(&harness, View::Industry, size);
        let _advisor = harness.get_by_label("Buy 990 x Tritanium");
    }
}

#[test]
fn ai_advisor_unconfigured_settings_cta_routes_to_settings() {
    // Live mode with the shipped defaults (no model named,
    // no keychain key): the Industry advisor surface must
    // show the one-click Configure CTA, and clicking it
    // must land on Settings where the provider card lives.
    let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
    app.state.daemon_logs_enabled = false; // never watch real EVE logs in tests
    let size = harness::VIEWPORTS[0];
    let mut harness = harness::shell_harness(app, size);
    harness::show_view(&mut harness, View::Industry);
    harness::assert_structural(&harness, View::Industry, size);

    harness
        .get_by_label("Configure Local / Keychain AI")
        .click();
    harness.run_steps(3);
    assert_eq!(
        harness.state().state.view,
        View::Settings,
        "Configure CTA must route to Settings"
    );
    let texts = harness::painter_texts(&harness.output().shapes);
    assert!(
        texts
            .iter()
            .any(|t| t.contains("AI provider (local / keychain)")),
        "Settings AI provider card must render after the CTA: {texts:?}"
    );
    harness::assert_structural(&harness, View::Settings, size);
}

#[test]
fn ai_advisor_demo_generate_answers_offline_through_real_click() {
    let size = harness::VIEWPORTS[1];
    let mut harness = harness::shell_harness(harness::demo_app(), size);
    harness::show_view(&mut harness, View::Pantry);
    assert!(harness.state().state.pantry_advisor.report.is_none());

    harness
        .get_by_label("Generate advisor recommendations")
        .click();
    harness.run_steps(3);
    let report = harness
        .state()
        .state
        .pantry_advisor
        .report
        .as_ref()
        .expect("demo Generate lands an offline report with no runtime or network");
    assert_eq!(report.model_id, mimir::pantry::ai_advisor::DEMO_MODEL_ID);
    assert!(!harness.state().state.pantry_advisor.in_flight);
    let texts = harness::painter_texts(&harness.output().shapes);
    assert!(
        texts.iter().any(|t| t.contains("Demo advisor")),
        "demo advisor summary must render: {texts:?}"
    );
    harness::assert_structural(&harness, View::Pantry, size);
}

/// Pixel goldens anchored on Linux, one per viewport, over
/// the Pantry advisor surface with a validated report.
#[cfg(target_os = "linux")]
#[test]
fn card_644_ai_advisor_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_644 ai advisor pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(demo_app_with_report(), size);
        harness::show_view(&mut harness, View::Pantry);
        harness::assert_structural(&harness, View::Pantry, size);
        let name = harness::snapshot_name("card_644", View::Pantry, size);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
