//! Card #645 star map suite: structural contract for the
//! Star Map view, GPU-vs-CPU token color parity on the
//! non-sRGB Unorm target (the #640 gamma lesson applied
//! to star_map.wgsl), plus Linux pixel goldens under
//! `tests/snapshots/card_645/`.

use std::sync::Arc;

use egui_kittest::Harness;
use glam::Vec3;
use mimir::app::state::View;
use mimir::starmap::graph::{SystemNode, UniverseGraph};
use mimir::starmap::{Camera3d, HeatmapMode};
use mimir::ui::canvases::star_map_wgpu::{build_star_instances, show_star_map, StarMapFrame};
use mimir::ui::tokens::TOKENS;

use crate::harness;

#[test]
fn starmap_view_structural_contract_at_both_viewports() {
    for size in harness::VIEWPORTS {
        let mut harness = harness::shell_harness(harness::demo_app(), size);
        harness::show_view(&mut harness, View::StarMap);
        harness::assert_structural(&harness, View::StarMap, size);
    }
}

fn parity_render(gpu_format: Option<wgpu::TextureFormat>) -> image::RgbaImage {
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
                        camera,
                        selected: Some(0),
                        stars: Arc::clone(&stars),
                        gates: Arc::new(Vec::new()),
                        route: Arc::new(Vec::new()),
                        spheres: Arc::new(Vec::new()),
                        stamp: 1,
                        target_format: gpu_format,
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
    let gpu = parity_render(Some(wgpu::TextureFormat::Rgba8Unorm));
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
