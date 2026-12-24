//! Card #643 Sankey-DAG suite: direct-canvas structural
//! contract (ribbons, purchase-leaf coverage rings, and a
//! Build/Buy toggle click proven through the RENDERED summary:
//! net profit, slot hours, Pantry coverage, and the Multibuy
//! block all change) plus the Industry view hosting the flow
//! open by default, with Linux pixel goldens under
//! `tests/snapshots/card_643/`.

use std::collections::{BTreeMap, HashSet};

use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use mimir::app::state::View;
use mimir::industry_dag::graph_from_chain;
use mimir::industry_dag::make_vs_buy::{
    plan_slot_hours, value_plan, BookLevel, EfficiencyProfile, JobFeeRates, OrderBooks,
    ValuationParams,
};
use mimir::industry_dag::DagGraph;
use mimir::names::industry_ref::IndustryRef;
use mimir::production_chain::{build_chain, build_plan, ChainNode};
use mimir::ui::canvases::sankey_dag::{self, SankeyCanvasState};
use mimir::ui::tokens::TOKENS;

use crate::harness;

/// The library fixture chain: Final Widget (300, manufacturing
/// blueprint 100) needs Widget Part x2 + Tritanium x5 per run;
/// Widget Part (200, reaction blueprint 101, batch 10) needs
/// Tritanium x7 per run. Building 300 x6 therefore runs 6
/// manufacturing + 2 reaction jobs and purchases 44 Tritanium;
/// buying the intermediate instead purchases 30 Tritanium +
/// 12 Widget Part and runs only the 6 manufacturing jobs.
fn fixture_ref() -> IndustryRef {
    let json = r#"{"materials":[{"typeId":100,"activityId":1,"materialTypeId":200,"quantity":2},{"typeId":100,"activityId":1,"materialTypeId":34,"quantity":5},{"typeId":101,"activityId":11,"materialTypeId":34,"quantity":7}],"products":[{"typeId":100,"activityId":1,"productTypeId":300,"quantity":1},{"typeId":101,"activityId":11,"productTypeId":200,"quantity":10}]}"#;
    IndustryRef::from_json(json).expect("fixture loads")
}

fn fixture_name(type_id: i64) -> String {
    match type_id {
        34 => "Tritanium".to_string(),
        200 => "Widget Part".to_string(),
        300 => "Final Widget".to_string(),
        other => format!("Type {other}"),
    }
}

/// Rig mirroring the Industry host frame: real chain, real
/// build plan, real `value_plan` valuation (NPC station, SCI 5%,
/// per-blueprint job times supplied), real Pantry coverage —
/// then canvas + summary lines + Multibuy block labels, exactly
/// the surfaces the acceptance toggle must move.
struct SankeyRig {
    canvas: SankeyCanvasState,
    industry: IndustryRef,
    tree: ChainNode,
    graph: DagGraph,
    books: OrderBooks,
    pantry: BTreeMap<i64, i64>,
}

impl SankeyRig {
    fn new() -> Self {
        let industry = fixture_ref();
        let tree = build_chain(&industry, 300, 6).expect("300 x6 chain");
        let graph = graph_from_chain(&tree).expect("graph");
        let mut books = OrderBooks::default();
        books.asks.insert(
            34,
            vec![BookLevel {
                price: 5.0,
                volume: 1_000,
            }],
        );
        books.asks.insert(
            200,
            vec![BookLevel {
                price: 50.0,
                volume: 100,
            }],
        );
        books.bids.insert(
            300,
            vec![BookLevel {
                price: 1_000.0,
                volume: 100,
            }],
        );
        Self {
            canvas: SankeyCanvasState::default(),
            industry,
            tree,
            graph,
            books,
            pantry: [(34, 10)].into_iter().collect(),
        }
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let plan = build_plan(&self.industry, &self.tree, &self.canvas.buy_type_ids).expect("plan");
        let purchases = plan.purchases.clone();
        let purchase_ids: HashSet<i64> = purchases.iter().map(|&(id, _)| id).collect();
        let valuation = value_plan(
            &plan,
            &purchases,
            300,
            6,
            &self.books,
            ValuationParams {
                accounting_level: 0,
                job_rates: Some(JobFeeRates::npc_station(0.05)),
            },
        );
        let slot_hours = plan_slot_hours(
            &plan,
            &|blueprint, activity| match (blueprint, activity) {
                (100, 1) => Some(600.0),
                (101, 11) => Some(1800.0),
                _ => None,
            },
            &|_blueprint| EfficiencyProfile::default(),
        );
        let coverage = sankey_dag::plan_coverage(&purchases, &self.pantry, &fixture_name);
        let display = sankey_dag::build_node_display(
            &self.graph,
            Some(&self.pantry),
            &self.books,
            &self.canvas.buy_type_ids,
            Some(&purchase_ids),
            Some(300),
            &fixture_name,
        );
        let _ = sankey_dag::show(
            ui,
            &mut self.canvas,
            &self.graph,
            &display,
            &fixture_name,
            Some(300),
            &std::collections::HashSet::new(),
            "kittest_sankey",
        );
        for line in sankey_dag::sankey_summary_lines(
            &valuation,
            &plan,
            slot_hours,
            true,
            true,
            Some(&coverage),
        ) {
            ui.label(line);
        }
        if !coverage.multibuy_block.is_empty() {
            ui.label(sankey_dag::SANKEY_MULTIBUY_HEADING);
            ui.label(&coverage.multibuy_block);
        }
    }
}

fn sankey_harness() -> Harness<'static, SankeyRig> {
    Harness::builder()
        .with_size(egui::vec2(2050.0, 760.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(|ui, rig: &mut SankeyRig| rig.show(ui), SankeyRig::new())
}

#[test]
fn sankey_canvas_renders_nodes_rings_and_toggle_click() {
    let mut harness = sankey_harness();
    harness.run_steps(4);
    // Structural paint bounds over the direct canvas.
    harness::check_paint_bounds(&harness.output().shapes, (2050.0, 760.0))
        .expect("sankey canvas paint bounds");
    for text in harness::painter_texts(&harness.output().shapes) {
        assert!(
            !harness::contains_raw_eve_id(&text),
            "painter text {text:?} looks like a raw EVE id"
        );
    }
    // Node cards carry resolved names; coverage text shows.
    let _tritanium = harness.get_by_label("Tritanium");

    // All-build summary, hand-computed from the fixture:
    // buy 44x5=220; job EIV (30x5+12x50)+14x5=820, fee 5% SCI +
    // 0.25% facility tax + 4% SCC = 9.25% = 75.85;
    // instant sell 6x1000=6000 less 7.5% tax = 5550;
    // net 5550-220-75.85=5254.15; slots (600x6+1800x2)/3600=2.00;
    // coverage floor(10/44)=22%; multibuy Tritanium x34.
    let before = harness::painter_texts(&harness.output().shapes);
    for expected in [
        "Net profit: +5,254.15 ISK",
        "Slot hours: 2.00",
        "Pantry coverage: 22%",
    ] {
        assert!(
            before.iter().any(|t| t == expected),
            "before toggle: {expected:?} not painted in {before:?}"
        );
    }
    assert!(
        before.iter().any(|t| t.contains("Tritanium x34")),
        "before toggle: multibuy not painted in {before:?}"
    );

    // Real click on the intermediate node's toggle flips
    // Build -> Buy through the same path the view uses.
    // AccessKit action click: snarl emits node-card AccessKit
    // bounds in GRAPH space (the layer transform is not
    // applied), so a kittest pointer click computed from
    // those bounds lands in the wrong place; assistive
    // activation is the reliable public path (same as a
    // screen reader). A raw pointer at the true on-screen
    // position also works — the drag hypothesis was wrong.
    harness.get_by_label("Buy Widget Part").click_accesskit();
    harness.run_steps(4);
    assert!(
        harness.state().canvas.is_bought(200),
        "toggle click must record the buy decision"
    );
    let _node_card = harness.get_by_label("Widget Part");

    // Bought intermediate, hand-computed: buy 30x5+12x50=750;
    // one job's EIV 750, fee 9.25%=69.375; net 5550-750-69.375=
    // 4730.625; slots 600x6/3600=1.00; coverage floor(10/42)=
    // 23%; multibuy asks for Tritanium x20 + Widget Part x12.
    let after = harness::painter_texts(&harness.output().shapes);
    for expected in [
        "Net profit: +4,730.63 ISK",
        "Slot hours: 1.00",
        "Pantry coverage: 23%",
    ] {
        assert!(
            after.iter().any(|t| t == expected),
            "after toggle: {expected:?} not painted in {after:?}"
        );
    }
    assert!(
        after.iter().any(|t| t.contains("Widget Part x12")),
        "after toggle: multibuy not painted in {after:?}"
    );
    assert!(
        !after.iter().any(|t| t == "Net profit: +5,254.15 ISK"),
        "stale pre-toggle net profit still painted"
    );
}

#[test]
fn industry_view_structural_contract_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        assert!(harness
            .state()
            .state
            .industry_chain_selected_type_id
            .is_none());
        harness::show_view(&mut harness, View::Industry);
        // Snarl settle allowance (see the pixel suite).
        harness.run_steps(9);
        harness::assert_structural(&harness, View::Industry, size);
        assert_eq!(
            harness.state().state.industry_chain_selected_type_id,
            Some(17404)
        );
        let texts = harness::painter_texts(&harness.output().shapes);
        assert!(
            texts.iter().any(|t| t.contains(sankey_dag::SANKEY_HEADING)),
            "flow heading not painted at {size:?}"
        );
        for expected in [
            "Stocked",
            "Deficit",
            "Output",
            "x 1,596",
            "5.75 ISK",
            "100%",
            "In Pantry",
            "Deficit · 1 needed",
            "2 direct inputs",
            "Build",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "canvas readout {expected:?} not painted at {size:?} in {texts:?}"
            );
        }
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "Quote needed")
                .count(),
            1,
            "the unpriced net profit must remain explicit"
        );
        assert!(texts
            .iter()
            .any(|text| text == "Self-Harmonizing Power Core"));
        assert!(texts.iter().any(|t| t == "Methodology"));
        assert!(!texts
            .iter()
            .any(|t| t == mimir::ui::industry::SANKEY_DISCLOSURE));

        let shapes = &harness.output().shapes;
        let text_clip = |label: &str| {
            let (clip, bounds) = shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == label => {
                        Some((shape.clip_rect, text.visual_bounding_rect()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{label:?} must be painted in the initial viewport"));
            assert!(
                clip.contains_rect(bounds),
                "{label:?} is clipped at {size:?}"
            );
            clip
        };
        let pane_clip = text_clip("Industry jobs");
        text_clip("4 jobs loaded, 3 in progress.");
        text_clip("Blueprints · 4");
        text_clip("Calculators");
        let ribbon_colors = [TOKENS.positive, TOKENS.danger, TOKENS.brass_sight];
        let ribbons: Vec<_> = shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => mesh.vertices.first().and_then(|vertex| {
                    ribbon_colors
                        .contains(&vertex.color)
                        .then_some((vertex.color, shape.clip_rect))
                }),
                _ => None,
            })
            .collect();
        for color in ribbon_colors {
            assert!(ribbons.iter().any(|ribbon| ribbon.0 == color));
        }
        let canvas_clip = ribbons[0].1;
        let node_title_y = |label: &str| {
            shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text)
                        if text.galley.text() == label
                            && canvas_clip.contains(text.visual_bounding_rect().center()) =>
                    {
                        Some(text.pos.y)
                    }
                    _ => None,
                })
                .expect("node title in flow canvas")
        };
        assert!((node_title_y("Small Blaster Battery") - node_title_y("Mexallon")).abs() <= 1.0);
        let share = canvas_clip.height() / pane_clip.height();
        assert!(
            (0.72..=0.77).contains(&share),
            "canvas takes {:.0}% of pane height at {size:?}",
            share * 100.0
        );
        harness.get_by_label("Blueprints · 4").click();
        harness.run_steps(3);
        assert!(harness::painter_texts(&harness.output().shapes)
            .iter()
            .any(|text| text == "4 blueprints loaded (2 originals, 2 copies)."));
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
    // Extra settle steps: egui-snarl measures node cards over
    // discard passes, so an under-settled frame can carry a
    // not-yet-converged card size; twelve steps converges
    // every card before the shutter (the app converges the
    // same way over its first frames).
    //
    // AA tolerance: snarl draws cards in ahash hash-set order
    // (runtime seeds differ per process) and egui allocates
    // glyph atlas rects in first-use order, so card TEXT
    // antialiasing varies by up to a few thousand sub-threshold
    // pixels between processes with identical geometry and
    // content (measured here: transform/layout prints were
    // bit-identical while pixels differed). The content
    // contract stays exact in the structural tests above;
    // these goldens allow the AA band only — real content
    // changes diff by tens of thousands of pixels.
    let mut canvas_harness = sankey_harness();
    canvas_harness.run_steps(12);
    canvas_harness.snapshot_options(
        "card_643/sankey_canvas_2050x760".to_string(),
        &harness::snapshot_options().max_failed_pixels(5000),
    );
    let mut results = canvas_harness.take_snapshot_results();
    // Industry view goldens at both shell viewports.
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Industry);
        // Same snarl settle allowance as the direct canvas.
        harness.run_steps(9);
        harness::assert_structural(&harness, View::Industry, size);
        let name = harness::snapshot_name("card_643", View::Industry, size);
        harness.snapshot_options(name, &harness::snapshot_options().max_failed_pixels(1000));
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
