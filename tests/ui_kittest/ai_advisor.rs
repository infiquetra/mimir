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
            buy_cost_isk: Some(4_950),
            liquidate_value_isk: Some(40),
            build_savings_isk: None,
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
    // Stamp the live input fingerprint like a real
    // landing does, so the panel reads fresh (the stale
    // badge path is covered by the fence unit tests).
    app.state.pantry_advisor.input_fingerprint = Some(app.state.advisor_inputs().fingerprint());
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
        harness
            .get_by_role_and_label(egui::Role::Group, "Pantry pane")
            .get_by_label("Buy 990 x Tritanium")
            .click();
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
        // From Pantry the click also jumps to Industry so
        // the highlight is actually visible (#644 repair).
        assert_eq!(
            harness.state().state.view,
            View::Industry,
            "Pantry click must activate Industry at {size:?}"
        );
        harness::assert_structural(&harness, View::Pantry, size);

        // Industry consumes the highlight. The paired Pantry pane owns the only advisor.
        harness::show_view(&mut harness, View::Industry);
        harness::assert_structural(&harness, View::Industry, size);
        assert!(harness
            .get_by_role_and_label(egui::Role::Group, "Industry pane")
            .query_by_label("AI Pantry Advisor")
            .is_none());
        harness
            .get_by_role_and_label(egui::Role::Group, "Pantry pane")
            .get_by_label("Buy 990 x Tritanium");
    }
}

#[test]
fn ai_advisor_unconfigured_settings_cta_routes_to_settings() {
    // Live mode with the shipped defaults (no model named,
    // no keychain key): the Pantry rail beside Industry must
    // show the one-click Configure CTA, and clicking it
    // must land on Settings where the provider card lives.
    let mut app = MimirApp::new(false, Arc::new(Mutex::new(Vec::new())), None, None);
    app.state.daemon_logs_enabled = false; // never watch real EVE logs in tests
    let size = harness::VIEWPORTS[0];
    let mut harness = harness::shell_harness(app, size);
    harness::show_view(&mut harness, View::Industry);
    harness::assert_structural(&harness, View::Industry, size);

    harness
        .get_by_role_and_label(egui::Role::Group, "Pantry pane")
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
        .get_by_role_and_label(egui::Role::Group, "Pantry pane")
        .get_by_label("Generate advice")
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

#[test]
fn ai_advisor_chain_click_highlights_real_sankey_node() {
    // #644 repair (P2-5): with a real chain product
    // selected, clicking the validated recommendation
    // highlights a node that actually exists on the
    // Industry Sankey canvas (frame color itself is
    // unit-proven in sankey_dag::tests).
    use mimir::industry_dag::graph_from_chain;
    use mimir::names::fitting_types::FittingTypes;
    use mimir::names::industry_ref::IndustryRef;
    use std::collections::BTreeMap;

    let industry = IndustryRef::load_bundled().expect("bundled industry data");
    let types = FittingTypes::load_bundled().expect("bundled catalogue");
    let chain = mimir::production_chain::build_chain(&industry, 17404, 1)
        .expect("Small Blaster Battery chain builds");
    let graph = graph_from_chain(&chain).expect("chain graph");
    let name_for = |type_id: i64| {
        types
            .lookup_by_id(type_id)
            .map(|row| row.name.clone())
            .unwrap_or_else(|| "Unknown Item".to_string())
    };
    let snapshot =
        PantryDagSnapshot::from_dag(&graph, Some(&BTreeMap::new()), None, &name_for, None);
    let report = demo_report(&snapshot);
    assert!(
        !report.actions.is_empty(),
        "empty-pantry chain must rank deficits"
    );
    let first = &report.actions[0];
    let expected_label = format!(
        "{} {} x {}",
        first.kind.label(),
        mimir::ui::widgets::format_count(first.quantity),
        first.item_name
    );
    let chain_types: Vec<i64> = graph.node_weights().map(|node| node.type_id).collect();
    for bottleneck in &first.bottleneck_type_ids {
        assert!(
            chain_types.contains(bottleneck),
            "highlight target {bottleneck} must be a chain node"
        );
    }

    for size in harness::VIEWPORTS {
        let mut app = harness::demo_app();
        app.state.industry_chain_selected_type_id = Some(17404);
        app.state.pantry_advisor.report = Some(report.clone());
        let mut harness = harness::shell_harness(app, size);
        // Click from Pantry (panel above the fold there);
        // the click activates Industry, landing on the
        // canvas that consumes the highlight.
        harness::show_view(&mut harness, View::Pantry);
        harness
            .get_by_role_and_label(egui::Role::Group, "Pantry pane")
            .get_by_label(&expected_label)
            .click();
        harness.run_steps(2);
        for bottleneck in &report.actions[0].bottleneck_type_ids {
            assert!(
                harness
                    .state()
                    .state
                    .pantry_advisor
                    .highlighted_type_ids
                    .contains(bottleneck),
                "bottleneck highlight must land at {size:?}"
            );
        }
        assert_eq!(
            harness.state().state.view,
            View::Industry,
            "click must jump to the Sankey canvas at {size:?}"
        );
        harness::assert_structural(&harness, View::Industry, size);
    }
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
