//! Card #653 smoke suite: every view, both viewports,
//! structural AccessKit/bounds/raw-id assertions on every
//! OS, plus Linux-only pixel goldens for the four distinct
//! workspace presets under `tests/snapshots/card_653/`
//! (8 non-duplicate goldens; per-view pixel renders mostly
//! re-render the same workspace, so presets are the unit).

use std::time::{Duration, Instant};

use mimir::app::state::View;

use crate::harness;

#[test]
fn command_deck_card_edges_align_at_both_window_sizes() {
    use egui::epaint::ClippedShape;
    use mimir::ui::tokens::TOKENS;

    fn section_rect(shapes: &[ClippedShape], heading: &str) -> egui::Rect {
        let title = shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == heading => Some(text.pos),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing section {heading}"));
        shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(frame)
                    if frame.fill == TOKENS.bg_panel && frame.rect.contains(title) =>
                {
                    Some(frame.rect)
                }
                _ => None,
            })
            .min_by(|a, b| a.area().total_cmp(&b.area()))
            .expect("section surface")
    }

    for size in harness::VIEWPORTS {
        let mut app = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut app, View::Dashboard);
        let shapes = &app.output().shapes;
        let [skills, wallet, jobs, fronts, recent] = [
            "Skill queue & hull unlocks",
            "Net worth & wallet velocity",
            "Active operations & mining",
            "Campaigns — Contested Frontlines",
            "Recent combat encounters",
        ]
        .map(|heading| section_rect(shapes, heading));
        let aligned = |a: f32, b: f32| (a - b).abs() <= 1.0;
        assert!(skills.right() < wallet.left() && wallet.right() < jobs.left());
        for sibling in [wallet, jobs] {
            assert!(aligned(skills.top(), sibling.top()));
            assert!(aligned(skills.bottom(), sibling.bottom()));
            assert!(aligned(skills.width(), sibling.width()));
        }
        assert!(aligned(fronts.left(), skills.left()) && aligned(fronts.right(), wallet.right()));
        assert!(aligned(recent.left(), jobs.left()) && aligned(recent.right(), jobs.right()));
        assert!(aligned(fronts.top(), recent.top()) && fronts.top() > skills.bottom());
        assert!(aligned(fronts.bottom(), recent.bottom()));
        assert!(jobs.right() <= size.0);
        // The lower row fills the visible pane, including both production clocks.
        assert!((0.0..32.0).contains(&(size.1 - fronts.bottom())));
        let frontline = shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "Heydieles" => {
                    Some(text.visual_bounding_rect())
                }
                _ => None,
            })
            .expect("demo frontline");
        assert!(shapes
            .iter()
            .any(|shape| matches!(&shape.shape, egui::Shape::Rect(bar)
            if bar.fill == TOKENS.cyan_telemetry && bar.rect.left() > frontline.right()
                && (bar.rect.center().y - frontline.center().y).abs() <= 1.5)));
        for prefix in ["Industry job · ", "Planetary extractor · "] {
            let clock = shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text.starts_with(prefix) => {
                        Some(text.visual_bounding_rect())
                    }
                    _ => None,
                })
                .expect("demo clock label");
            assert!(
                fronts.contains_rect(clock),
                "{prefix} outside panel at {size:?}"
            );
        }
        let balance = shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "250.3M" => {
                    Some(text.visual_bounding_rect())
                }
                _ => None,
            })
            .expect("active pilot balance");
        let card = shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Rect(frame)
                    if frame.fill == TOKENS.bg_brass_tint && frame.rect.contains_rect(balance) =>
                {
                    Some(frame.rect)
                }
                _ => None,
            })
            .expect("selected pilot card");
        assert!(card.right() - balance.right() >= 14.0);
    }
}

#[test]
fn raw_eve_id_detector_matches_only_raw_patterns() {
    assert!(harness::contains_raw_eve_id("#90000001"));
    assert!(harness::contains_raw_eve_id("Item #34"));
    assert!(harness::contains_raw_eve_id("90000001"));
    assert!(!harness::contains_raw_eve_id("Tritanium"));
    assert!(!harness::contains_raw_eve_id("1,234,567 ISK"));
    assert!(!harness::contains_raw_eve_id("Skill level 5"));
    assert!(!harness::contains_raw_eve_id("#hashtag"));
}

#[test]
fn bounds_checker_rejects_deliberately_offscreen_and_cutoff_widgets() {
    // Mutation regression (P1-3): the old clip-rect check
    // could not fail. Both an entirely off-screen button
    // and a screen-cut button must now produce Err, while
    // an on-screen button passes.
    let size = (1280.0, 800.0);
    let run_probe = |rect: egui::Rect| -> Result<(), String> {
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(size.0, size.1))
            .with_step_dt(harness::STEP_DT)
            .build_ui_state(
                move |ui, _: &mut ()| {
                    ui.put(rect, egui::Button::new("Bounds probe"));
                },
                (),
            );
        harness.run_steps(2);
        harness::check_paint_bounds(&harness.output().shapes, size)
    };
    let on_screen = egui::Rect::from_min_size(egui::pos2(40.0, 40.0), egui::vec2(160.0, 32.0));
    assert!(run_probe(on_screen).is_ok(), "on-screen button must pass");
    let off_screen = egui::Rect::from_min_size(egui::pos2(5000.0, 5000.0), egui::vec2(160.0, 32.0));
    assert!(
        run_probe(off_screen).is_err(),
        "off-screen button must fail the bounds check"
    );
    let cut_off = egui::Rect::from_min_size(egui::pos2(1200.0, 40.0), egui::vec2(600.0, 32.0));
    assert!(
        run_probe(cut_off).is_err(),
        "screen-cut button must fail the bounds check"
    );
}

#[test]
fn every_view_structural_contract_at_both_viewports() {
    assert_eq!(View::ALL.len(), 17);
    // One-time process catalogue parses happen before
    // the clock (production startup pays them once);
    // the budget below measures the 34 frame renders.
    harness::warm_shared_catalogues();
    let started = Instant::now();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        for view in View::ALL {
            harness::show_view_steps(&mut harness, view, 1);
            harness::assert_structural(&harness, view, size);
        }
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "[UI_KITTEST] structural suite took {elapsed:?}, budget is 10s"
    );
}

/// Pixel goldens are anchored on Linux (Lavapipe in CI):
/// one render per distinct workspace preset per viewport
/// (8 goldens), e.g.
/// `tests/snapshots/card_653/command_deck_1440x900.png`.
#[cfg(target_os = "linux")]
#[test]
fn card_653_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_653 pixel snapshots") {
        return;
    }
    // One merged SnapshotResults for both viewport harnesses, as
    // egui_kittest requires (it panics on unmerged drops).
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        for workspace in mimir::ui::tiles::Workspace::ALL {
            let first = workspace.preset_views()[0];
            harness::show_view(&mut harness, first);
            harness::assert_structural(&harness, first, size);
            let name = format!(
                "card_653/{}_{}x{}",
                workspace.id_stem(),
                size.0 as u32,
                size.1 as u32
            );
            harness.snapshot_options(name, &harness::snapshot_options());
        }
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
