//! Card #640 radial fitting wheel + polar envelope suite:
//! shell-level structural contract for the Fittings view
//! (wheel slot AccessKit labels incl. empty slots,
//! provenance popovers, live demo polar envelope) at both
//! viewports, direct-canvas interaction tests (module
//! state cycling in every ring band plus a real tech-3
//! subsystem ring, zero-slot Capsule safety, CPU heatmap
//! fallback with no RenderState), a GPU/CPU pixel-parity
//! test through the real `CallbackTrait` on a non-sRGB
//! target (#640 repair), plus Linux pixel goldens under
//! `tests/snapshots/card_640/` for the direct canvases
//! only — the full Fittings workspace renders are owned
//! canonically by `card_653/fitting_hangar_*`.

use std::collections::HashMap;

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use mimir::app::state::View;
use mimir::esi::models::{CharacterFitting, FittingItem};
use mimir::fitting::dogma_pipeline::ModuleState;
use mimir::fitting::polar_envelope::{MissileParams, TurretParams, WeaponParams};
use mimir::names::fitting_types::FittingTypes;
use mimir::names::resolver::NameResolver;
use mimir::ui::canvases::polar_wgpu::{show_polar_envelope, PolarInput};
use mimir::ui::canvases::radial_fit::{build_wheel_model, next_module_state, show_radial_wheel};
use mimir::ui::tokens::TOKENS;

use crate::harness;

fn accesskit_labels(harness: &Harness<'_, mimir::MimirApp>) -> Vec<String> {
    // Label-role nodes (empty wheel slots) carry their
    // text as the AccessKit value, not the label.
    harness
        .root()
        .children_recursive()
        .filter_map(|node| {
            let ak = node.accesskit_node();
            ak.label().or_else(|| ak.value().map(|v| v.to_string()))
        })
        .collect()
}

#[test]
fn fittings_wheel_labels_at_both_viewports() {
    harness::warm_dogma();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::Fittings);
        // The sample ship that has empty slots.
        harness.state_mut().state.fittings_selected_fitting_id = Some(1);
        harness.run_steps(2);
        // The polar envelope needs the background Dogma
        // catalogue, drained inside the Fittings branch.
        for _ in 0..10 {
            if accesskit_labels(&harness)
                .iter()
                .any(|l| l.contains("200mm AutoCannon I"))
            {
                break;
            }
            harness.run_steps(2);
        }
        harness::assert_structural(&harness, View::Fittings, size);
        let labels = accesskit_labels(&harness);
        // Demo Brawler: HiSlot0 is a real bundled turret
        // (200mm AutoCannon I), so the wheel slot AND the
        // polar weapon selector both carry its name.
        assert!(
            labels.iter().any(|l| l.starts_with("High Slot 1: ")),
            "high slot label missing at {size:?}: {labels:?}"
        );
        // Empty slots carry labeled non-interactive nodes.
        assert!(
            labels.iter().any(|l| l.ends_with(": Empty")),
            "empty slot label missing at {size:?}: {labels:?}"
        );
        // A Rifter is not tech-3: no subsystem ring at all.
        assert!(
            !labels.iter().any(|l| l.starts_with("Subsystem Slot")),
            "phantom subsystem slot on a Rifter at {size:?}: {labels:?}"
        );
        assert!(
            labels.iter().any(|l| l == "About the fitting wheel info"),
            "wheel provenance missing at {size:?}"
        );
        assert!(
            labels.iter().any(|l| l == "About the polar envelope info"),
            "polar provenance missing at {size:?}"
        );
        // Live envelope in demo: the turret resolves to
        // selectable weapon options and a painted axis
        // (optimal 1 km + 2x falloff 5.16 km = 11 km).
        assert!(
            labels.iter().any(|l| l.contains("200mm AutoCannon I")),
            "demo polar weapon missing at {size:?}: {labels:?}"
        );
        let texts = harness::painter_texts(&harness.output().shapes);
        assert!(
            texts.iter().any(|t| t.contains("11 km")),
            "demo polar axis missing at {size:?}: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("No envelope")),
            "demo polar envelope is in its empty state at {size:?}"
        );
        let shapes = &harness.output().shapes;
        let panel_for = |heading: &str| {
            let heading = shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Text(t) if t.galley.job.text == heading => {
                        Some(t.visual_bounding_rect())
                    }
                    _ => None,
                })
                .expect("visible instrument title");
            shapes
                .iter()
                .find_map(|s| match &s.shape {
                    egui::Shape::Rect(r)
                        if r.fill == TOKENS.bg_panel
                            && r.stroke.width > 0.0
                            && r.rect.contains_rect(heading)
                            && r.rect.width() < size.0 * 0.65 =>
                    {
                        assert!(
                            s.clip_rect.expand(1.0).contains_rect(r.rect),
                            "instrument clipped at {size:?}: {:?} in {:?}",
                            r.rect,
                            s.clip_rect
                        );
                        Some(r.rect)
                    }
                    _ => None,
                })
                .expect("instrument frame")
        };
        let wheel = panel_for("Fitting wheel");
        let polar = panel_for("Polar application envelope");
        assert!(
            (wheel.top() - polar.top()).abs() < 1.0
                && (wheel.bottom() - polar.bottom()).abs() < 1.0
        );
        assert!(wheel.right() < polar.left() && polar.width() > wheel.width());
        let speed = harness.get_by_role_and_label(egui::accesskit::Role::Slider, "Target speed");
        assert!(polar.contains_rect(speed.rect()));
        for node in harness.root().children_recursive() {
            let label = node
                .accesskit_node()
                .label()
                .or_else(|| node.value())
                .unwrap_or_default();
            if label.starts_with("High Slot ")
                || label.starts_with("Medium Slot ")
                || label.starts_with("Low Slot ")
                || label.starts_with("Rig Slot ")
                || label.starts_with("Shield Explosive resistance")
            {
                assert!(
                    wheel.contains_rect(node.rect()),
                    "outside wheel frame: {label}"
                );
            }
        }
        speed.set_value_accesskit(600.0);
        harness.run_steps(2);
        assert_eq!(
            harness
                .get_by_role_and_label(egui::accesskit::Role::Slider, "Target speed")
                .accesskit_node()
                .numeric_value(),
            Some(600.0)
        );
    }
}

#[test]
fn saved_fit_selector_switches_the_instruments_and_actions() {
    let mut app = harness::shell_harness(harness::demo_app(), harness::VIEWPORTS[1]);
    harness::show_view(&mut app, View::Fittings);
    let original = app.state().state.fittings_selected_fitting_id;
    app.get_by_label("Resistance layer").click();
    app.run_steps(2);
    app.get_by_role_and_label(egui::accesskit::Role::Button, "Armor")
        .click();
    app.run_steps(2);
    assert!(accesskit_labels(&app)
        .iter()
        .any(|label| label.starts_with("Armor Thermal resistance")));
    app.get_by_label("Choose saved fitting: Close-range Rifter")
        .click();
    app.run_steps(3);
    app.get_by_label("Mission Runner · Rifter").click();
    app.run_steps(3);
    assert_ne!(original, app.state().state.fittings_selected_fitting_id);
    app.get_by_label("Choose saved fitting: Mission Runner");
    app.get_by_label("Fit actions").click();
    app.run_steps(3);
    app.get_by_label("Copy as EFT");
    app.get_by_label("Edit a copy in Vardis");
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
        texts
            .iter()
            .any(|t| t.contains("Offline modules contribute no bonuses")),
        "wheel methodology text missing after popover click: {texts:?}"
    );
}

#[test]
fn polar_provenance_popover_opens_with_methodology() {
    harness::warm_dogma();
    let size = harness::VIEWPORTS[1];
    let mut harness = harness::shell_harness(harness::demo_app(), size);
    harness::show_view(&mut harness, View::Fittings);
    harness
        .get_by_label("About the polar envelope info")
        .click();
    harness.run_steps(3);
    let mut texts = harness::painter_texts(&harness.output().shapes);
    texts.extend(accesskit_labels(&harness));
    assert!(
        texts.iter().any(|t| t.contains("wrecking/glancing")),
        "polar methodology text missing after popover click: {texts:?}"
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

fn rig_catalogue() -> FittingTypes {
    FittingTypes::from_json(
        r#"{"types":[
            {"typeId":587,"typeName":"Fixture Frigate","categoryId":6,"slotEffects":[],"hiSlots":3.0,"medSlots":3.0,"lowSlots":4.0,"rigSlots":3.0,"cpuOutput":150.0,"powerOutput":45.0},
            {"typeId":670,"typeName":"Capsule","categoryId":6,"slotEffects":[]},
            {"typeId":29990,"typeName":"Fixture Tech-3 Cruiser","categoryId":6,"slotEffects":[],"hiSlots":0.0,"medSlots":0.0,"lowSlots":0.0,"rigSlots":3.0,"maxSubSystems":5.0,"cpuOutput":300.0,"powerOutput":550.0},
            {"typeId":700,"typeName":"Fixture Turret","categoryId":7,"slotEffects":[12],"cpu":5.0,"power":6.0},
            {"typeId":701,"typeName":"Fixture Propulsion","categoryId":7,"slotEffects":[13],"cpu":15.0,"power":10.0}
        ]}"#,
    )
    .expect("fixture catalogue")
}

fn rig_resolver() -> NameResolver {
    let mut resolver = NameResolver::new();
    resolver.insert(587, "Fixture Frigate".to_string());
    resolver.insert(670, "Capsule".to_string());
    resolver.insert(29990, "Fixture Tech-3 Cruiser".to_string());
    resolver.insert(700, "Fixture Turret".to_string());
    resolver.insert(701, "Fixture Propulsion".to_string());
    resolver
}

fn rig_item(flag: &str, type_id: i64) -> FittingItem {
    FittingItem {
        flag: flag.to_string(),
        quantity: 1,
        type_id,
    }
}

impl WheelRig {
    fn frigate() -> Self {
        let fitting = CharacterFitting {
            fitting_id: 42,
            name: "Fixture".to_string(),
            description: None,
            ship_type_id: 587,
            items: vec![
                rig_item("HiSlot0", 700),
                rig_item("HiSlot1", 700),
                rig_item("MedSlot0", 701),
                rig_item("LoSlot0", 701),
                rig_item("RigSlot0", 700),
            ],
        };
        Self {
            fitting,
            catalogue: rig_catalogue(),
            resolver: rig_resolver(),
            states: HashMap::new(),
        }
    }

    /// Real tech-3 shape: `subsystem_layout` true from a
    /// `maxSubSystems` hull, so High/Medium/Low capacities
    /// are suppressed and occupancy alone places slots.
    fn tech3() -> Self {
        let fitting = CharacterFitting {
            fitting_id: 44,
            name: "Fixture T3C".to_string(),
            description: None,
            ship_type_id: 29990,
            items: vec![
                rig_item("HiSlot0", 700),
                rig_item("MedSlot0", 701),
                rig_item("SubSystemSlot0", 701),
                rig_item("SubSystemSlot1", 700),
            ],
        };
        Self {
            fitting,
            catalogue: rig_catalogue(),
            resolver: rig_resolver(),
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
        if let Some(flag) = show_radial_wheel(ui, &model, "kittest") {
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

fn wheel_harness(rig: WheelRig) -> Harness<'static, WheelRig> {
    Harness::builder()
        .with_size(egui::vec2(900.0, 760.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(|ui, rig: &mut WheelRig| rig.show(ui), rig)
}

#[test]
fn wheel_slot_click_cycles_module_states() {
    let mut harness = wheel_harness(WheelRig::frigate());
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
fn wheel_clicks_cycle_every_ring_band() {
    let mut harness = wheel_harness(WheelRig::frigate());
    harness.run_steps(3);
    // Every band is clickable and cycles independently.
    for (online, active) in [
        (
            "Medium Slot 1: Fixture Propulsion (Online)",
            "Medium Slot 1: Fixture Propulsion (Active)",
        ),
        (
            "Low Slot 1: Fixture Propulsion (Online)",
            "Low Slot 1: Fixture Propulsion (Active)",
        ),
        (
            "Rig Slot 1: Fixture Turret (Online)",
            "Rig Slot 1: Fixture Turret (Active)",
        ),
    ] {
        harness.get_by_label(online).click();
        harness.run_steps(2);
        let _ = harness.get_by_label(active);
    }
    // Empty slots are present as labeled, non-button nodes.
    let empty = harness.get_by_label("High Slot 3: Empty");
    assert_eq!(
        empty.accesskit_node().role(),
        egui::accesskit::Role::Label,
        "empty slot must not pose as a button"
    );
}

#[test]
fn tech3_wheel_shows_subsystem_ring_and_cycles_it() {
    // Model-level: a maxSubSystems hull gets five rings
    // with subsystem_layout set (the production path, not
    // an invented Rifter subsystem row).
    let rig = WheelRig::tech3();
    let model = build_wheel_model(
        &rig.fitting,
        Some(&rig.catalogue),
        &rig.resolver,
        &rig.states,
        None,
    );
    assert!(model.subsystem_layout, "fixture hull must be tech-3");
    assert_eq!(model.rings.len(), 5);
    assert_eq!(model.rings[4].slots.len(), 5);

    let mut harness = wheel_harness(WheelRig::tech3());
    harness.run_steps(3);
    harness
        .get_by_label("Subsystem Slot 1: Fixture Propulsion (Online)")
        .click();
    harness.run_steps(2);
    let _ = harness.get_by_label("Subsystem Slot 1: Fixture Propulsion (Active)");
    // Suppressed-dimension occupancy still renders.
    let _ = harness.get_by_label("High Slot 1: Fixture Turret (Online)");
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
    let mut harness = wheel_harness(rig);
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
        pin_range_km: None,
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

fn polar_render(
    input: PolarInput,
    gpu_format: Option<mimir::ui::canvases::GpuFormats>,
) -> image::RgbaImage {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 400.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, _: &mut ()| show_polar_envelope(ui, "parity", &input, gpu_format),
            (),
        );
    harness.run_steps(2);
    harness.render().expect("polar harness render")
}

fn pixel(img: &image::RgbaImage, x: u32, y: u32) -> [i32; 3] {
    let p = img.get_pixel(x, y).0;
    [i32::from(p[0]), i32::from(p[1]), i32::from(p[2])]
}

fn assert_pixel_parity(cpu: &image::RgbaImage, gpu: &image::RgbaImage, x: u32, y: u32, what: &str) {
    let (c, g) = (pixel(cpu, x, y), pixel(gpu, x, y));
    for channel in 0..3 {
        // Justified tolerance: both paths mix the same
        // linear token colors; the GPU now applies egui's
        // exact sRGB curve and the CPU writes Color32
        // bytes, so only 8-bit quantization (plus possible
        // 1-step dither) may differ: <= 2/255 per channel.
        assert!(
            (c[channel] - g[channel]).abs() <= 2,
            "{what} pixel ({x},{y}) channel {channel}: CPU {c:?} vs GPU {g:?}"
        );
    }
}

/// GPU pixel parity (#640 repair, P1-1): the SAME envelope
/// through the real paint callback on `Rgba8Unorm` (the
/// non-sRGB gamma framebuffer every real window gets) must
/// match the CPU fallback's token colors at full, zero,
/// and flat-partial application points. Before the repair
/// the GPU wrote linear values verbatim and the full
/// point read (9,166,81) against the CPU's (52,211,153).
#[test]
fn polar_gpu_pixels_match_cpu_fallback_on_unorm_target() {
    if !harness::adapter_available_or_skip("polar GPU parity") {
        return;
    }
    let turret = PolarInput {
        params: WeaponParams::Turret(TurretParams {
            tracking: 400.0,
            signature_resolution: 40_000.0,
            optimal_m: 10_000.0,
            falloff_m: 5_000.0,
        }),
        target_sig_radius_m: 40.0,
        max_transversal_ms: 3_000.0,
        pin_range_km: None,
    };
    let cpu = polar_render(turret, None);
    let gpu = polar_render(
        turret,
        Some(mimir::ui::canvases::GpuFormats {
            color: wgpu::TextureFormat::Rgba8Unorm,
            depth: None,
        }),
    );
    assert_eq!(cpu.dimensions(), gpu.dimensions());
    // Plot rect in the 900x400 harness is ~(52,8)-(892,246):
    // full application at low transversal inside optimal,
    // zero at close range under top transversal.
    assert_pixel_parity(&cpu, &gpu, 300, 235, "full application");
    assert_pixel_parity(&cpu, &gpu, 70, 25, "zero application");
    // Ground truth: the CPU full point is the positive
    // token itself, so parity is anchored to design color.
    let full = pixel(&cpu, 300, 235);
    let token = [
        i32::from(TOKENS.positive.r()),
        i32::from(TOKENS.positive.g()),
        i32::from(TOKENS.positive.b()),
    ];
    for channel in 0..3 {
        assert!(
            (full[channel] - token[channel]).abs() <= 2,
            "CPU full pixel {full:?} is not the positive token {token:?}"
        );
    }

    // Flat partial plateau: sig/explosion-radius caps the
    // missile at exactly 0.40 over the sample area, away
    // from every contour level on both paths.
    let missile = PolarInput {
        params: WeaponParams::Missile(MissileParams {
            explosion_radius_m: 100.0,
            explosion_velocity_ms: 100.0,
            damage_reduction_factor: 0.5,
            max_range_m: 50_000.0,
        }),
        target_sig_radius_m: 40.0,
        max_transversal_ms: 3_000.0,
        pin_range_km: None,
    };
    let cpu = polar_render(missile, None);
    let gpu = polar_render(
        missile,
        Some(mimir::ui::canvases::GpuFormats {
            color: wgpu::TextureFormat::Rgba8Unorm,
            depth: None,
        }),
    );
    assert_pixel_parity(&cpu, &gpu, 300, 235, "partial application");
}

/// Pixel goldens anchored on Linux: direct-canvas wheel
/// and CPU-fallback renders only. The full Fittings
/// workspace at both viewports is canonically covered by
/// `card_653/fitting_hangar_*` (the old byte-identical
/// `card_640/fittings_*` duplicates were removed).
#[cfg(target_os = "linux")]
#[test]
fn card_640_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_640 pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    let mut frigate_harness = wheel_harness(WheelRig::frigate());
    frigate_harness.run_steps(3);
    frigate_harness.snapshot_options(
        "card_640/wheel_canvas_900x760".to_string(),
        &harness::snapshot_options(),
    );
    results.extend(frigate_harness.take_snapshot_results());

    let mut tech3_harness = wheel_harness(WheelRig::tech3());
    tech3_harness.run_steps(3);
    tech3_harness.snapshot_options(
        "card_640/wheel_tech3_900x760".to_string(),
        &harness::snapshot_options(),
    );
    results.extend(tech3_harness.take_snapshot_results());

    let input = PolarInput {
        params: WeaponParams::Turret(TurretParams {
            tracking: 400.0,
            signature_resolution: 40_000.0,
            optimal_m: 10_000.0,
            falloff_m: 5_000.0,
        }),
        target_sig_radius_m: 40.0,
        max_transversal_ms: 3_000.0,
        pin_range_km: None,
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
