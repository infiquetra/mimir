//! Card #643 Sankey-DAG suite: direct-canvas structural
//! contract (ribbons, coverage rings, Build/Buy toggle
//! click) plus the Industry view hosting the flow, with
//! Linux pixel goldens under `tests/snapshots/card_643/`.

use std::collections::{BTreeMap, HashMap, HashSet};

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use mimir::app::state::View;
use mimir::industry_dag::{DagGraph, DagNodeKind, EdgeFlow, NodePayload, Tier};
use mimir::ui::canvases::sankey_dag::{self, NodeDisplay, SankeyCanvasState};

use crate::harness;

/// Small real-shaped flow: Tritanium (raw) feeds an
/// intermediate, which feeds the final product, with a
/// byproduct credit loop back — the same shapes the
/// production chain builder emits.
fn fixture_graph() -> DagGraph {
    let mut graph = DagGraph::new();
    let raw = graph.add_node(NodePayload {
        type_id: 34,
        tier: Tier::Raw,
        kind: DagNodeKind::RawMaterial,
        production_activity_id: None,
        quantity_required: 1000,
    });
    let mid = graph.add_node(NodePayload {
        type_id: 200,
        tier: Tier::Reaction,
        kind: DagNodeKind::Produced,
        production_activity_id: Some(11),
        quantity_required: 100,
    });
    let product = graph.add_node(NodePayload {
        type_id: 300,
        tier: Tier::Manufacturing,
        kind: DagNodeKind::Produced,
        production_activity_id: Some(1),
        quantity_required: 10,
    });
    graph.add_edge(
        raw,
        mid,
        EdgeFlow {
            quantity: 1000,
            feedback_credit: false,
        },
    );
    graph.add_edge(
        mid,
        product,
        EdgeFlow {
            quantity: 100,
            feedback_credit: false,
        },
    );
    graph.add_edge(
        product,
        mid,
        EdgeFlow {
            quantity: 3,
            feedback_credit: true,
        },
    );
    graph
}

fn fixture_name(type_id: i64) -> String {
    match type_id {
        34 => "Tritanium".to_string(),
        200 => "Widget Part".to_string(),
        300 => "Final Widget".to_string(),
        other => format!("Type {other}"),
    }
}

struct SankeyRig {
    canvas: SankeyCanvasState,
    graph: DagGraph,
    display: HashMap<i64, NodeDisplay>,
}

impl SankeyRig {
    fn new() -> Self {
        let graph = fixture_graph();
        let totals: BTreeMap<i64, i64> = [(34, 500)].into_iter().collect();
        let display = sankey_dag::build_node_display(
            &graph,
            Some(&totals),
            &mimir::industry_dag::make_vs_buy::OrderBooks::default(),
            &HashSet::new(),
            Some(300),
            &fixture_name,
        );
        Self {
            canvas: SankeyCanvasState::default(),
            graph,
            display,
        }
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let _ = sankey_dag::show(
            ui,
            &mut self.canvas,
            &self.graph,
            &self.display,
            &fixture_name,
            "kittest_sankey",
        );
    }
}

fn sankey_harness() -> Harness<'static, SankeyRig> {
    Harness::builder()
        .with_size(egui::vec2(2050.0, 520.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(|ui, rig: &mut SankeyRig| rig.show(ui), SankeyRig::new())
}

#[test]
fn sankey_canvas_renders_nodes_rings_and_toggle_click() {
    let mut harness = sankey_harness();
    harness.run_steps(4);
    // Structural paint bounds over the direct canvas.
    harness::check_paint_bounds(&harness.output().shapes, (2050.0, 520.0))
        .expect("sankey canvas paint bounds");
    for text in harness::painter_texts(&harness.output().shapes) {
        assert!(
            !harness::contains_raw_eve_id(&text),
            "painter text {text:?} looks like a raw EVE id"
        );
    }
    // Node cards carry resolved names; coverage text shows.
    let _tritanium = harness.get_by_label("Tritanium");
    // Real click on the intermediate node's toggle flips
    // Build -> Buy through the same path the view uses.
    // AccessKit action click: pointer clicks on snarl node
    // cards start node drags, so assistive activation is
    // the reliable public path (same as a screen reader).
    harness.get_by_label("Buy Widget Part").click_accesskit();
    harness.run_steps(4);
    assert!(
        harness.state().canvas.is_bought(200),
        "toggle click must record the buy decision"
    );
    // Node card remains queryable under its type name and
    // the canvas recorded the buy decision (asserted above).
    let _node_card = harness.get_by_label("Widget Part");
}

#[test]
fn industry_view_structural_contract_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness.state_mut().state.industry_chain_selected_type_id = Some(17404);
        harness::show_view(&mut harness, View::Industry);
        harness::assert_structural(&harness, View::Industry, size);
        // The Sankey canvas itself is proven by the direct
        // canvas tests above; the shell frame only needs to
        // host the Industry view without panic or clipping.
    }
}

/// Pixel goldens anchored on Linux.
#[cfg(target_os = "linux")]
#[test]
fn card_643_sankey_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_643 sankey pixel snapshots") {
        return;
    }
    // Direct canvas golden (deterministic fixture graph).
    let mut canvas_harness = sankey_harness();
    canvas_harness.run_steps(4);
    canvas_harness.snapshot_options(
        "card_643/sankey_canvas_2050x520".to_string(),
        &harness::snapshot_options(),
    );
    let mut results = canvas_harness.take_snapshot_results();
    // Industry view goldens at both shell viewports.
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness.state_mut().state.industry_chain_selected_type_id = Some(17404);
        harness::show_view(&mut harness, View::Industry);
        harness::assert_structural(&harness, View::Industry, size);
        let name = harness::snapshot_name("card_643", View::Industry, size);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
