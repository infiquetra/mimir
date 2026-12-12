//! Card #645 star map suite: structural contract for the
//! Star Map view, GPU-vs-CPU token color parity on the
//! non-sRGB Unorm target (the #640 gamma lesson applied
//! to star_map.wgsl), plus Linux pixel goldens under
//! `tests/snapshots/card_645/`.

use std::sync::Arc;

use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use glam::Vec3;
use mimir::app::state::View;
use mimir::starmap::graph::{SystemNode, UniverseGraph};
use mimir::starmap::picking::project_to_screen;
use mimir::starmap::{Camera3d, HeatmapMode};
use mimir::ui::canvases::star_map_wgpu::{
    build_star_instances, show_star_map, workspace_camera, StarMapFrame,
};
use mimir::ui::canvases::GpuFormats;
use mimir::ui::tokens::TOKENS;

use crate::harness;

#[test]
fn starmap_view_structural_contract_at_both_viewports() {
    let graph = UniverseGraph::bundled().expect("bundled universe");
    let origin = graph
        .node(graph.index_of(30_002_086).expect("Turnur"))
        .unwrap();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::StarMap);
        harness::assert_structural(&harness, View::StarMap, size);

        let bounds = |label| {
            let bounds = harness
                .get_by_label(label)
                .accesskit_node()
                .bounding_box()
                .unwrap_or_else(|| panic!("missing bounds for {label}"));
            egui::Rect::from_min_max(
                egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
            )
        };
        let canvas = bounds("Star Map canvas");
        let pane = harness
            .output()
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Rect(panel)
                    if panel.fill == TOKENS.bg_panel && panel.rect.contains_rect(canvas) =>
                {
                    Some(panel.rect)
                }
                _ => None,
            })
            .min_by(|a, b| a.area().total_cmp(&b.area()))
            .expect("Star Map pane background");
        let find = bounds("Find system");
        let layer = bounds("Security");
        let planner = bounds("Jump settings");
        let height_fraction = canvas.height() / pane.height();
        assert!(
            (0.65..=0.72).contains(&height_fraction),
            "canvas height fraction at {size:?}: {height_fraction}"
        );
        assert!(
            (find.center().y - layer.center().y).abs() <= 5.0,
            "toolbar wraps at {size:?}"
        );
        assert!(
            planner.top() >= canvas.bottom() && pane.contains_rect(planner),
            "jump planner is off screen at {size:?}"
        );
        assert_eq!(
            harness.get_by_label("Find system").accesskit_node().role(),
            egui::Role::TextInput
        );

        let labels = harness::painter_texts(&harness.output().shapes);
        for name in ["Turnur", "Jita", "Wormhole subway", "6 verified hops"] {
            assert!(
                labels.iter().any(|label| label == name),
                "{name} missing at {size:?}"
            );
        }
        let mut callouts = Vec::new();
        for name in ["Amarr", "Ahbazon", "Tama", "Vard", "Turnur"] {
            let bounds = harness
                .output()
                .shapes
                .iter()
                .find_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text)
                        if text.galley.text() == name && canvas.contains(text.pos) =>
                    {
                        Some(text.galley.rect.translate(text.pos.to_vec2()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing map callout for {name} at {size:?}"));
            assert!(
                callouts
                    .iter()
                    .all(|prior| !bounds.expand(TOKENS.spacing_item_x).intersects(*prior)),
                "crowded map callout for {name} at {size:?}"
            );
            callouts.push(bounds);
        }
        assert!(
            harness
                .output()
                .shapes
                .iter()
                .any(|clipped| matches!(&clipped.shape,
            egui::Shape::Path(path) if path.closed && path.points.len() >= 32
                && path.stroke.color == egui::epaint::ColorMode::Solid(TOKENS.cyan_telemetry)
                && canvas.contains_rect(egui::Rect::from_points(&path.points)))),
            "missing visible jump range rim at {size:?}"
        );
        let starmap = &harness.state().state.starmap;
        assert!(starmap.origin_system_id.is_none());
        assert_eq!(starmap.cached_spheres.len(), 1);
        let sphere = starmap.cached_spheres[0].center_radius;
        assert_eq!(&sphere[..3], &origin.position_ly().to_array());
        assert!(sphere[3] > 0.0);

        let cards: Vec<_> = harness
            .output()
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(card)
                    if card.fill == TOKENS.bg_deck
                        && card.stroke.width == TOKENS.starmap_border_stroke
                        && card.rect.top() > canvas.bottom()
                        && clipped.clip_rect.expand(0.5).contains_rect(card.rect) =>
                {
                    Some(card.rect)
                }
                _ => None,
            })
            .collect();
        let expected_cards = if size.0 == 1440.0 { 5 } else { 4 };
        assert_eq!(cards.len(), expected_cards, "visible hop cards at {size:?}");
        let first = cards[0];
        for card in &cards[1..] {
            assert_eq!(card.y_range(), first.y_range(), "hop card alignment");
            assert!((card.width() - first.width()).abs() <= 0.5);
        }
        let effect = harness
            .output()
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == "Cataclysmic Variable 3" => {
                    assert!(!text.galley.elided);
                    Some(text.galley.rect.translate(text.pos.to_vec2()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing J001348 effect at {size:?}"));
        assert!(cards.iter().any(|card| card.contains_rect(effect)));

        harness.event(egui::Event::PointerMoved(first.center()));
        harness.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(-size.0, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        harness.run_steps(3);
        assert!(
            harness::painter_texts(&harness.output().shapes)
                .iter()
                .any(|label| label == "Thera"),
            "last hop card is unreachable at {size:?}"
        );
    }
}

fn parity_render(gpu_format: Option<GpuFormats>) -> image::RgbaImage {
    let graph = UniverseGraph::from_parts(
        vec![SystemNode {
            system_id: 30000142,
            name: "Jita".to_string(),
            region_id: 10000002,
            security: 0.9,
            position_m: [0.0, 0.0, 0.0],
        }],
        Vec::new(),
    );
    let stars = Arc::new(build_star_instances(
        &graph,
        HeatmapMode::Security,
        Some(0),
        None,
        None,
    ));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 400.0))
        .with_step_dt(harness::STEP_DT)
        .build_ui_state(
            move |ui, camera: &mut Camera3d| {
                let rect = ui.max_rect();
                let _ = show_star_map(
                    ui,
                    rect,
                    StarMapFrame {
                        graph: &graph,
                        fixed_pulse_seconds: None,
                        camera,
                        selected: Some(0),
                        stars: Arc::clone(&stars),
                        gates: Arc::new(Vec::new()),
                        route: Arc::new(Vec::new()),
                        spheres: Arc::new(Vec::new()),
                        stamp: 1,
                        gpu_formats: gpu_format,
                        mode: HeatmapMode::Security,
                        picker: None,
                        route_legs: &[],
                        sphere_nodes: &[],
                    },
                );
            },
            Camera3d::new(Vec3::ZERO, 10.0),
        );
    harness.run_steps(3);
    harness.render().expect("star map parity render")
}

#[test]
fn demo_threat_pulses_render_identical_consecutive_frames() {
    if !harness::adapter_available_or_skip("Star Map demo pulses") {
        return;
    }
    let graph = UniverseGraph::shared_bundled().unwrap();
    let picker = mimir::starmap::picking::StarPicker::shared_bundled().unwrap();
    let mut state = mimir::app::state::AppState::new(true);
    state.intel.seed_demo(state.now_utc().timestamp());
    let mut map = Harness::builder()
        .with_size(egui::vec2(1280.0, 800.0))
        .with_step_dt(0.25)
        .with_context_setup(mimir::ui::theme::apply)
        .build_ui_state(
            |ui, state| {
                mimir::ui::starmap::show(
                    ui,
                    state,
                    Some(mimir::ui::starmap::StarMapData {
                        graph: &graph,
                        picker: &picker,
                        gpu_formats: Some(GpuFormats {
                            color: wgpu::TextureFormat::Rgba8Unorm,
                            depth: None,
                        }),
                        location_link: mimir::starmap::waypoint_guard::LocationLink::Demo,
                    }),
                );
            },
            state,
        );
    map.run_steps(3);
    assert!(map
        .state()
        .starmap
        .cached_stars
        .iter()
        .any(|star| star.threat > 0.01));
    let first = map.render().expect("first demo frame");
    map.run_steps(1);
    let second = map.render().expect("second demo frame");
    assert_eq!(first.dimensions(), second.dimensions());
    assert_eq!(
        first
            .pixels()
            .zip(second.pixels())
            .filter(|(a, b)| a != b)
            .count(),
        0
    );
}

fn pixel(img: &image::RgbaImage, x: u32, y: u32) -> [i32; 3] {
    let p = img.get_pixel(x, y).0;
    [i32::from(p[0]), i32::from(p[1]), i32::from(p[2])]
}

/// Gamma parity (#645 applying #640 P1-1): the same star
/// through the real paint callback on `Rgba8Unorm` (the
/// non-sRGB gamma framebuffer) must match the CPU
/// fallback's token color at the billboard core.
#[test]
fn star_gpu_pixels_match_cpu_fallback_on_unorm_target() {
    if !harness::adapter_available_or_skip("star map GPU parity") {
        return;
    }
    let cpu = parity_render(None);
    let gpu = parity_render(Some(GpuFormats {
        color: wgpu::TextureFormat::Rgba8Unorm,
        depth: None,
    }));
    assert_eq!(cpu.dimensions(), gpu.dimensions());
    let (cx, cy) = (450, 200);
    let (c, g) = (pixel(&cpu, cx, cy), pixel(&gpu, cx, cy));
    // The GPU billboard core alpha is 0.95, so its center
    // blends 5% toward the abyss background in encoded
    // space; the CPU circle is opaque. Gamma parity is
    // proven against the alpha-blended token expectation
    // (an unencoded linear write would land far darker).
    let bg = [
        i32::from(TOKENS.bg_abyss.r()),
        i32::from(TOKENS.bg_abyss.g()),
        i32::from(TOKENS.bg_abyss.b()),
    ];
    for channel in 0..3 {
        let expected =
            (f64::from(c[channel]) * 0.95 + f64::from(bg[channel]) * 0.05).round() as i32;
        assert!(
            (expected - g[channel]).abs() <= 2,
            "star core channel {channel}: blended CPU {c:?} vs GPU {g:?}"
        );
    }
    // Ground truth: CPU core is the sec_high token itself.
    let token = [
        i32::from(TOKENS.sec_high.r()),
        i32::from(TOKENS.sec_high.g()),
        i32::from(TOKENS.sec_high.b()),
    ];
    for channel in 0..3 {
        assert!(
            (c[channel] - token[channel]).abs() <= 2,
            "CPU core {c:?} is not the sec_high token {token:?}"
        );
    }
}

/// Opening and reset preserve the known-space field at common canvas sizes.
#[test]
fn workspace_camera_keeps_most_known_space_stars_on_canvas() {
    let graph = UniverseGraph::bundled().expect("bundled universe");
    let camera = workspace_camera(&graph);
    for size in [glam::Vec2::new(590.0, 360.0), glam::Vec2::new(510.0, 360.0)] {
        let view_projection = camera.view_projection(size.x / size.y);
        let on_canvas = graph
            .nodes()
            .iter()
            .filter(|node| !node.is_wormhole_space())
            .filter(|node| {
                project_to_screen(node.position_ly(), view_projection, size).is_some_and(|screen| {
                    screen.x >= 0.0
                        && screen.x <= size.x
                        && screen.y >= 0.0
                        && screen.y <= size.y
                        && (0.0..=1.0).contains(&screen.z)
                })
            })
            .count();
        assert!(
            on_canvas > 5_000,
            "workspace camera projects only {on_canvas} known-space stars at {size:?}"
        );
    }
}

/// Pixel goldens anchored on Linux, one per viewport.
#[cfg(target_os = "linux")]
#[test]
fn card_645_starmap_pixel_snapshots_linux() {
    if !harness::adapter_available_or_skip("card_645 star map pixel snapshots") {
        return;
    }
    let mut results = egui_kittest::SnapshotResults::default();
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::StarMap);
        harness::assert_structural(&harness, View::StarMap, size);
        let name = format!("card_645/starmap_{}x{}", size.0 as u32, size.1 as u32);
        harness.snapshot_options(name, &harness::snapshot_options());
        results.extend(harness.take_snapshot_results());
    }
    drop(results);
}
