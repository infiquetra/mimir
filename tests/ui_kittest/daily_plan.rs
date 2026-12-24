//! Today's plan on the Command Deck, through the real shell on the bundled
//! demo market. Nothing here reaches the network.
use crate::harness;
use egui_kittest::{kittest::Queryable, Harness};
use mimir::app::shell::MimirApp;

fn planned(size: (f32, f32)) -> Harness<'static, MimirApp> {
    harness::warm_shared_catalogues();
    let mut h = harness::shell_harness(harness::demo_app(), size);
    h.run_steps(3);
    h.get_by_label("Today's plan").click();
    h.run_steps(3);
    h.get_by_label("Make today's plan").click();
    h.run_steps(3);
    h
}

#[test]
fn daily_plan_opens_from_the_deck_and_lists_steps_for_every_pilot() {
    for size in harness::VIEWPORTS {
        let mut h = planned(size);
        let state = &h.state().state;
        assert!(!state.daily_plan.loading(), "demo needs no lookups");
        let ready = state
            .daily_plan
            .ready
            .as_ref()
            .expect("the demo has a plan");
        assert!(ready.plan.lines.len() >= 5 && ready.plan.profit > 0.0);
        assert!(ready.gaps.is_empty());
        for label in ["Expected profit", "Cash to put in", "Your time", "Why"] {
            h.get_by_label(label);
        }
        for text in harness::painter_texts(&h.output().shapes) {
            assert!(!harness::contains_raw_eve_id(&text), "raw id in {text:?}");
            assert!(!text.contains("Unknown Item"), "{text:?}");
        }
        h.get_by_label("Back to dashboard").click();
        h.run_steps(3);
        assert!(!h.state().state.daily_plan.open);
        h.get_by_label("Today's plan");
    }
}

#[test]
fn daily_plan_with_no_time_left_offers_only_what_fits() {
    let mut h = planned(harness::VIEWPORTS[0]);
    h.state_mut().state.daily_plan.minutes = 5.0;
    h.get_by_label("Make today's plan").click();
    h.run_steps(3);
    let plan = &h.state().state.daily_plan.ready.as_ref().unwrap().plan;
    assert!(plan.minutes <= 5.0 + 1e-6);
}

#[cfg(target_os = "linux")]
#[test]
fn daily_plan_snapshots() {
    if !harness::adapter_available_or_skip("Today's plan") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut h = planned(size);
        h.set_render_cursor(false);
        h.run_steps(1);
        h.snapshot_options(
            format!("daily_plan/steps_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        results.extend(h.take_snapshot_results());
    }
    drop(results);
}
