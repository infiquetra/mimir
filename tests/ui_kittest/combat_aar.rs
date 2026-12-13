//! Card #641 Combat AAR suite: structural contract for
//! the Combat AAR view at both viewports (synchronized
//! timeline, damage ledger, fit-comparison BOM, and AI
//! coaching panel), demo-encounter text assertions, plus
//! Linux pixel goldens under `tests/snapshots/card_641/`.
//! The demo app has zero backends: rendering proves the
//! offline contract (no network, no disk) by construction.

use egui::epaint::ColorMode;
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use mimir::app::state::{AarTab, View};
use mimir::fitting::dogma_catalogue::shared_bundled_dogma;
use mimir::names::{fitting_types::FittingTypes, resolver::NameResolver};
use mimir::ui::{combat_aar, theme, tokens::TOKENS};
use mimir::MimirApp;

use crate::harness;

fn accesskit_texts(harness: &egui_kittest::Harness<'_, mimir::MimirApp>) -> Vec<String> {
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

pub(super) fn full_pane_harness(size: (f32, f32)) -> Harness<'static, MimirApp> {
    let resolver = NameResolver::new();
    let types = FittingTypes::shared_bundled().expect("bundled fitting types");
    let dogma = shared_bundled_dogma().expect("bundled dogma");
    Harness::builder()
        .with_context_setup(theme::apply)
        .with_size(egui::vec2(size.0, size.1))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, app: &mut MimirApp| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    combat_aar::show(
                        ui,
                        &mut app.state,
                        &resolver,
                        Some(&types),
                        Some(&dogma),
                        None,
                    );
                });
            },
            harness::demo_app(),
        )
}

fn painted_text(harness: &Harness<'_, MimirApp>, text: &str) -> (egui::Rect, egui::Rect) {
    harness
        .output()
        .shapes
        .iter()
        .find_map(|shape| match &shape.shape {
            egui::Shape::Text(galley) if galley.galley.job.text == text => {
                Some((shape.shape.visual_bounding_rect(), shape.clip_rect))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no painted text for {text:?}"))
}

fn assert_overview_geometry(harness: &Harness<'_, MimirApp>, compact: bool) {
    assert_eq!(harness.state().state.combat_aar.tab, AarTab::Timeline);
    let (heading, pane_clip) = painted_text(harness, "Tactical findings");
    let (chart_heading, _) = painted_text(harness, "Damage rate");
    assert!((chart_heading.top() - heading.top()).abs() < 4.0);

    let mut header = egui::Rect::NOTHING;
    for text in ["Fight 1", "Damage", "Timeline", "Fit", "AI", "Evidence 80%"] {
        let (bounds, clip) = painted_text(harness, text);
        assert!(
            clip.contains_rect(bounds),
            "header {text:?} is clipped at {bounds:?} in {clip:?}"
        );
        header |= bounds;
    }
    assert!(
        header.height() < 26.0,
        "report controls wrap into more than one row: {header:?}"
    );
    for text in [
        "10,110 HP",
        "3,000 HP",
        "94 s",
        "Artem S3",
        "Untyped damage: 4,200 HP",
    ] {
        let (bounds, clip) = painted_text(harness, text);
        assert!(
            clip.contains_rect(bounds),
            "finding {text:?} is clipped at {bounds:?} in {clip:?}"
        );
        assert!(bounds.left() >= heading.left() - 2.0);
    }
    if compact {
        let (bounds, clip) = painted_text(harness, "Telemetry and range pin");
        assert!(
            clip.contains_rect(bounds),
            "telemetry control is clipped at {bounds:?} in {clip:?}"
        );
    }
    for color in [TOKENS.negative, TOKENS.cyan_telemetry] {
        let (bounds, plot_clip) = harness
            .output()
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Path(path)
                    if path.points.len() > 10
                        && path.stroke.color == ColorMode::Solid(color)
                        && pane_clip.intersects(shape.clip_rect) =>
                {
                    Some((shape.shape.visual_bounding_rect(), shape.clip_rect))
                }
                _ => None,
            })
            .expect("damage series must paint from the demo encounter");
        assert!(
            pane_clip.contains_rect(plot_clip),
            "chart is cut by the pane: {plot_clip:?} vs {pane_clip:?}"
        );
        assert!(
            plot_clip.expand(2.0).contains_rect(bounds),
            "damage series is clipped at {bounds:?} in {plot_clip:?}"
        );
        assert!(plot_clip.right() <= heading.left());
        assert!(
            (0.45..0.56).contains(&(plot_clip.width() / pane_clip.width())),
            "chart does not take about 55% of the pane: {plot_clip:?} vs {pane_clip:?}"
        );
    }
}

#[test]
fn combat_aar_overview_fits_the_companion_strip_and_full_pane() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut strip = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut strip, View::CombatAar);
        harness::assert_structural(&strip, View::CombatAar, size);
        assert_overview_geometry(&strip, true);

        let mut full = full_pane_harness(size);
        full.run_steps(3);
        harness::assert_structural(&full, View::CombatAar, size);
        assert_overview_geometry(&full, false);
    }
}

#[test]
fn combat_aar_damage_tab_structural_at_both_viewports() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::CombatAar);
        harness.get_by_label("Damage").click_accesskit();
        harness.run_steps(3);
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
            "10,110 HP",
            "3,000 HP",
            "Untyped damage: 4,200 HP",
        ] {
            assert!(
                any_contains(&texts, expected),
                "damage tab missing {expected:?} at {size:?}; texts: {texts:?}"
            );
        }
    }
}

#[test]
fn combat_aar_encounter_picker_resets_replay_and_coaching() {
    let mut harness = full_pane_harness(harness::VIEWPORTS[0]);
    let report = &mut harness.state_mut().state.combat_aar;
    let mut second = report.encounters[0].clone();
    second.started_at = Some("2026.11.29 12:00:00".to_owned());
    report.encounters.push(second);
    report.scrub_seconds = 24.0;
    report.ai_summary = Some("Earlier encounter coaching".to_owned());
    harness.run_steps(3);

    harness.get_by_label("Encounter").click_accesskit();
    harness.run_steps(3);
    harness
        .get_by_label("Fight 2 (2026.11.29 12:00:00)")
        .click_accesskit();
    harness.run_steps(3);

    let report = &harness.state().state.combat_aar;
    assert_eq!(report.selected_encounter, 1);
    assert_eq!(report.scrub_seconds, 0.0);
    assert!(report.ai_summary.is_none());
    assert!(!report.ai_generate_requested);
}

#[test]
fn combat_aar_timeline_and_panels_render_offline() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::CombatAar);
        harness
            .get_by_label("Telemetry and range pin")
            .click_accesskit();
        harness
            .get_by_role_and_label(egui::Role::Slider, "Replay (s)")
            .set_value_accesskit(24.0);
        harness.run_steps(3);
        harness::assert_structural(&harness, View::CombatAar, size);
        let texts = accesskit_texts(&harness);
        for expected in [
            "Damage rate",
            "HP/s · 5 s average",
            "Capacitor (%)",
            "Range (km)",
            "Range pin:",
            "at 24 s",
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

        harness.get_by_label("Fit").click_accesskit();
        harness.run_steps(3);
        harness::assert_structural(&harness, View::CombatAar, size);
        let texts = accesskit_texts(&harness);
        for expected in ["Comparison sources", "Baseline:", "Candidate:", "BOM mode:"] {
            assert!(
                any_contains(&texts, expected),
                "fit tab missing {expected:?} at {size:?}"
            );
        }

        harness.get_by_label("AI").click_accesskit();
        harness.run_steps(3);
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

/// Pixel goldens anchored on Linux: the Damage tab and the landing timeline.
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
            format!("card_641/timeline_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        harness.state_mut().state.combat_aar.tab = AarTab::Damage;
        harness.run_steps(3);
        harness::assert_structural(&harness, View::CombatAar, size);
        harness.snapshot_options(
            format!("card_641/damage_{}x{}", size.0 as u32, size.1 as u32),
            &harness::snapshot_options(),
        );
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
