use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::{app::state::AppState, exploration::wanderer::Snapshot, ui::chain::evidence};

#[path = "../fixtures/chain.rs"]
mod fixture;
use fixture::{fixture, MAP, NOW};

fn panel(incomplete: bool, size: (f32, f32)) -> Harness<'static, AppState> {
    let mut state = AppState::new(false);
    state.exploration = harness::demo_app().state.exploration.clone();
    let graph = state.gate_graph().unwrap();
    let (map, mut signatures) = fixture(
        graph.resolve_system("Jita").unwrap(),
        graph.resolve_system("Outuni").unwrap(),
    );
    if incomplete {
        signatures["data"].as_array_mut().unwrap().pop();
    }
    let snapshot = Snapshot::parse(
        MAP,
        map.to_string().as_bytes(),
        signatures.to_string().as_bytes(),
        &state.exploration.as_ready().unwrap().reference,
    )
    .unwrap();
    let mut h = Harness::builder()
        .with_context_setup(mimir::ui::theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, state| {
                mimir::ui::widgets::card(ui, |ui| {
                    evidence(ui, state, &graph, Some(&snapshot), NOW)
                });
            },
            state,
        );
    h.run_steps(3);
    if !incomplete {
        let roll = h
            .query_by_label("Roll · Jita / Outuni")
            .or_else(|| h.query_by_label("Roll · Outuni / Jita"))
            .unwrap();
        roll.click();
        h.run_steps(3);
    }
    h
}

#[test]
fn shared_chain_overlay_reports_and_rolling_controls() {
    for size in harness::VIEWPORTS {
        for incomplete in [false, true] {
            let mut h = panel(incomplete, size);
            h.get_by_label("Connection evidence");
            h.get_by_label("Wanderer · Paired signatures only · Confirm in game");
            h.get_by_label("Duplicate reports combined · 1");
            if incomplete {
                h.get_by_label("Wanderer · Unverified link");
                h.get_by_label("No eligible connections · Gates remain available");
                assert!(h.query_by_label("Add cold").is_none());
            } else {
                for label in [
                    "Wanderer · 1 min ago",
                    "Battleship or smaller · 59 min left",
                    "Cold",
                    "100MN / 500MN Prop-Hot",
                    "HIC Devoter Zero-Mass",
                    "HIC Onyx Zero-Mass",
                    "Before shrink",
                    "Before collapse",
                ] {
                    h.get_by_label(label);
                }
                for action in ["Add cold", "Add hot", "Add Devoter", "Add Onyx"] {
                    h.get_by_label(action).click();
                    h.run_steps(2);
                }
                assert!(harness::painter_texts(&h.output().shapes)
                    .join(" ")
                    .contains("500,811,000"));
            }
            h.check_accessibility();
            harness::check_paint_bounds(&h.output().shapes, size).unwrap();
            for text in harness::painter_texts(&h.output().shapes) {
                assert!(!harness::contains_raw_eve_id(&text));
            }
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn shared_chain_overlay_evidence_snapshots() {
    if !harness::adapter_available_or_skip("Wanderer chain evidence") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for (case, incomplete) in [("verified", false), ("unverified", true)] {
        for size in harness::VIEWPORTS {
            let mut h = panel(incomplete, size);
            h.snapshot_options(
                format!("card_698/{case}_{}x{}", size.0 as u32, size.1 as u32),
                &harness::snapshot_options(),
            );
            results.extend(h.take_snapshot_results());
        }
    }
    drop(results);
}
