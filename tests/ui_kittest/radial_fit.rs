//! Card #640 radial fitting wheel + polar envelope suite:
//! shell-level structural contract for the Fittings view
//! (wheel slot AccessKit labels, provenance popover) at both
//! viewports, direct-canvas interaction tests (module state
//! cycling through AccessKit clicks, zero-slot Capsule
//! safety, CPU heatmap fallback with no RenderState), plus
//! Linux pixel goldens under `tests/snapshots/card_640/`.

use std::collections::HashMap;

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use mimir::app::state::View;
use mimir::esi::models::{CharacterFitting, FittingItem};
use mimir::fitting::dogma_pipeline::ModuleState;
use mimir::fitting::polar_envelope::{TurretParams, WeaponParams};
use mimir::names::fitting_types::FittingTypes;
use mimir::names::resolver::NameResolver;
use mimir::ui::canvases::polar_wgpu::{show_polar_envelope, PolarInput};
use mimir::ui::canvases::radial_fit::{build_wheel_model, next_module_state, show_radial_wheel};

use crate::harness;

fn accesskit_labels(harness: &Harness<'_, mimir::MimirApp>) -> Vec<String> {
    harness
        .root()
        .children_recursive()
        .filter_map(|node| node.accesskit_node().label())
        .collect()
}

#[test]
fn fittings_wheel_labels_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Fittings);
        harness::assert_structural(&harness, View::Fittings, size);
        let labels = accesskit_labels(&harness);
        // Demo seeds "Demo Brawler" selected: its HiSlot0 and
        // SubSystemSlot0 rows must surface as labeled slots.
        assert!(
            labels.iter().any(|l| l.starts_with("High Slot 1: ")),
            "high slot label missing at {size:?}: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l.starts_with("Subsystem Slot 1: ")),
            "subsystem slot label missing at {size:?}: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "About the fitting wheel info"),
            "wheel provenance missing at {size:?}"
        );
        assert!(
            labels.iter().any(|l| l == "About the polar envelope info"),
            "polar provenance missing at {size:?}"
        );
    }
}

#[test]
fn wheel_provenance_popover_opens_with_methodology() {
    let size = harness::VIEWPORTS[0];
    let mut harness = harness::shell_harness(harness::demo_app(), size);
    harness::show_view(&mut harness, View::Fittings);
    harness.get_by_label("About the fitting wheel info").click();
    harness.run_steps(3);
    let texts = harness::painter_texts(&harness.output().shapes);
    assert!(
        texts.iter().any(|t| t.contains("planning state")),
        "wheel methodology text missing after popover click: {texts:?}"
    );
}

/// Direct-canvas state: mirrors the real caller's contract
/// (model rebuilt from state each frame; clicks cycle the
/// caller-owned map, never canvas-local state).
struct WheelRig {
    fitting: CharacterFitting,
    catalogue: FittingTypes,
    resolver: NameResolver,
    states: HashMap<(i64, String), ModuleState>,
}

impl WheelRig {
    fn frigate() -> Self {
        let catalogue = FittingTypes::from_json(
            r#"{"types":[
                {"typeId":587,"typeName":"Fixture Frigate","categoryId":6,"slotEffects":[],"hiSlots":3.0,"medSlots":3.0,"lowSlots":4.0,"rigSlots":3.0,"cpuOutput":150.0,"powerOutput":45.0},
                {"typeId":670,"typeName":"Capsule","categoryId":6,"slotEffects":[]},
                {"typeId":700,"typeName":"Fixture Turret","categoryId":7,"slotEffects":[12],"cpu":5.0,"power":6.0},
                {"typeId":701,"typeName":"Fixture Propulsion","categoryId":7,"slotEffects":[13],"cpu":15.0,"power":10.0}
            ]}"#,
        )
        .expect("fixture catalogue");
        let mut resolver = NameResolver::new();
        resolver.insert(587, "Fixture Frigate".to_string());
        resolver.insert(670, "Capsule".to_string());
        resolver.insert(700, "Fixture Turret".to_string());
        resolver.insert(701, "Fixture Propulsion".to_string());
        let fitting = CharacterFitting {
            fitting_id: 42,
            name: "Fixture".to_string(),
            description: None,
            ship_type_id: 587,
            items: vec![
                FittingItem {
                    flag: "HiSlot0".to_string(),
                    quantity: 1,
                    type_id: 700,
                },
                FittingItem {
                    flag: "HiSlot1".to_string(),
                    quantity: 1,
                    type_id: 700,
                },
                FittingItem {
                    flag: "MedSlot0".to_string(),
                    quantity: 1,
                    type_id: 701,
                },
            ],
        };
        Self {
            fitting,
            catalogue,
            resolver,
            states: HashMap::new(),
        }
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let model = build_wheel_model(
            &self.fitting,
            Some(&self.catalogue),
            &self.resolver,
            &self.states,
            None,
        );
        if let Some(flag) = show_radial_wheel(ui, &model) {
            let current = self
                .states
                .get(&(self.fitting.fitting_id, flag.clone()))
                .copied()
                .unwrap_or(ModuleState::Online);
            self.states
                .insert((self.fitting.fitting_id, flag), next_module_state(current));
        }
    }
}

#[test]
fn wheel_slot_click_cycles_module_states() {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 760.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(|ui, rig: &mut WheelRig| rig.show(ui), WheelRig::frigate());
    harness.run_steps(3);
    for expected in [
        "High Slot 1: Fixture Turret (Online)",
        "High Slot 1: Fixture Turret (Active)",
        "High Slot 1: Fixture Turret (Overheated)",
        "High Slot 1: Fixture Turret (Offline)",
        "High Slot 1: Fixture Turret (Online)",
    ] {
        harness.get_by_label(expected).click();
        harness.run_steps(2);
    }
    // The fifth click above landed back on Online and was
    // clicked again by the loop's final get: state is now
    // Active — the label proves the full ladder rather than
    // a two-state toggle.
    let _ = harness.get_by_label("High Slot 1: Fixture Turret (Active)");
    // The untouched sibling slot keeps its own state.
    let _ = harness.get_by_label("High Slot 2: Fixture Turret (Online)");
}

#[test]
fn capsule_wheel_renders_empty_without_slots() {
    let mut rig = WheelRig::frigate();
    rig.fitting = CharacterFitting {
        fitting_id: 43,
        name: "Pod".to_string(),
        description: None,
        ship_type_id: 670,
        items: Vec::new(),
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 760.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(|ui, rig: &mut WheelRig| rig.show(ui), rig);
    harness.run_steps(3);
    let texts = harness::painter_texts(&harness.output().shapes);
    assert!(
        texts.iter().any(|t| t.contains("no fitted slots")),
        "capsule empty-state text missing: {texts:?}"
    );
    assert!(
        harness::check_paint_bounds(&harness.output().shapes, (900.0, 760.0)).is_ok(),
        "capsule wheel escapes its canvas"
    );
}

#[test]
fn polar_cpu_fallback_paints_heatmap_mesh_headless() {
    // No RenderState in a raw harness: gpu_format None is the
    // exact production fallback condition.
    let input = PolarInput {
        params: WeaponParams::Turret(TurretParams {
            tracking: 400.0,
            signature_resolution: 40_000.0,
            optimal_m: 10_000.0,
            falloff_m: 5_000.0,
        }),
        target_sig_radius_m: 40.0,
        max_transversal_ms: 3_000.0,
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 400.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, _: &mut ()| show_polar_envelope(ui, "kittest", &input, None),
            (),
        );
    harness.run_steps(2);
    let texts = harness::painter_texts(&harness.output().shapes);
    assert!(
        texts.iter().any(|t| t.contains("20 km")),
        "range axis label missing: {texts:?}"
    );
    let mesh_vertices: usize = harness
        .output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Mesh(mesh) => Some(mesh.vertices.len()),
            _ => None,
        })
        .sum();
    // 64x64 cells x 4 vertices = 16,384 heatmap vertices.
    assert!(
        mesh_vertices >= 16_384,
        "CPU heatmap mesh too small: {mesh_vertices} vertices"
    );
}

/// Pixel goldens anchored on Linux: the real Fittings view
/// (wheel + honest polar empty state on demo data) at both
/// viewports, plus direct-canvas wheel and fallback renders.
#[cfg(target_os = "linux")]
#[test]
fn card_640_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_640 pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Fittings);
        harness::assert_structural(&harness, View::Fittings, size);
        let name = harness::snapshot_name("card_640", View::Fittings, size);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }

    let mut wheel_harness = Harness::builder()
        .with_size(egui::vec2(900.0, 760.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(|ui, rig: &mut WheelRig| rig.show(ui), WheelRig::frigate());
    wheel_harness.run_steps(3);
    wheel_harness.snapshot_options(
        "card_640/wheel_canvas_900x760".to_string(),
        &harness::snapshot_options(),
    );
    results.extend(wheel_harness.take_snapshot_results());

    let input = PolarInput {
        params: WeaponParams::Turret(TurretParams {
            tracking: 400.0,
            signature_resolution: 40_000.0,
            optimal_m: 10_000.0,
            falloff_m: 5_000.0,
        }),
        target_sig_radius_m: 40.0,
        max_transversal_ms: 3_000.0,
    };
    let mut polar_harness = Harness::builder()
        .with_size(egui::vec2(900.0, 400.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, _: &mut ()| show_polar_envelope(ui, "kittest", &input, None),
            (),
        );
    polar_harness.run_steps(2);
    polar_harness.snapshot_options(
        "card_640/polar_fallback_900x400".to_string(),
        &harness::snapshot_options(),
    );
    results.extend(polar_harness.take_snapshot_results());
    drop(results);
}
