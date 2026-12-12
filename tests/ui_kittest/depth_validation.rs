//! P0-1 regression (#645 repair): both custom wgpu
//! canvases (star map + polar envelope) must validate
//! against the egui pass WITH a `Depth32Float`
//! attachment (the live shell since `depth_buffer: 32`)
//! and WITHOUT one (headless kittest). The shipped
//! `depth_stencil: None` pipelines passed every kittest
//! while the real app aborted on its first frame,
//! because egui_kittest's snapshot renderer never
//! attaches depth. This suite therefore drives
//! `egui_wgpu::Renderer` directly with production
//! `RendererOptions`, its own depth attachment, and a
//! wgpu validation error scope around the whole frame.

use std::sync::Arc;

use glam::Vec3;
use mimir::fitting::polar_envelope::{TurretParams, WeaponParams};
use mimir::starmap::graph::{SystemNode, UniverseGraph};
use mimir::starmap::{Camera3d, HeatmapMode};
use mimir::ui::canvases::polar_wgpu::{show_polar_envelope, PolarInput};
use mimir::ui::canvases::star_map_wgpu::{
    build_gate_instances, build_sphere_instances, build_star_instances, show_star_map,
    StarMapFrame, DEPTH_FORMAT,
};
use mimir::ui::canvases::GpuFormats;

use crate::harness;

fn turret_input() -> PolarInput {
    PolarInput {
        params: WeaponParams::Turret(TurretParams {
            tracking: 400.0,
            signature_resolution: 40_000.0,
            optimal_m: 10_000.0,
            falloff_m: 5_000.0,
        }),
        target_sig_radius_m: 40.0,
        max_transversal_ms: 3_000.0,
        pin_range_km: None,
    }
}

/// Render one frame containing BOTH canvases through a
/// real `egui_wgpu::Renderer` whose pass carries the
/// given depth attachment. Returns the captured
/// validation error text, if any.
fn validation_error_for(depth: Option<wgpu::TextureFormat>) -> Option<String> {
    let options = eframe::egui_wgpu::RendererOptions {
        depth_stencil_format: depth,
        ..eframe::egui_wgpu::RendererOptions::PREDICTABLE
    };
    let render_state =
        egui_kittest::wgpu::create_render_state(egui_kittest::wgpu::default_wgpu_setup(), options);
    let formats = GpuFormats {
        color: render_state.target_format,
        depth,
    };

    // Two-node universe: every star-map pipeline draws
    // (stars, gates, route legs reuse the gate pipeline,
    // one range sphere).
    let graph = UniverseGraph::from_parts(
        vec![
            SystemNode {
                system_id: 30000142,
                name: "Jita".to_string(),
                region_id: 10000002,
                security: 0.9,
                position_m: [0.0, 0.0, 0.0],
            },
            SystemNode {
                system_id: 30000144,
                name: "Perimeter".to_string(),
                region_id: 10000002,
                security: 0.9,
                position_m: [2.0e16, 0.0, 0.0],
            },
        ],
        vec![(0, 1)],
    );
    let stars = Arc::new(build_star_instances(
        &graph,
        HeatmapMode::Security,
        Some(0),
        None,
        None,
    ));
    let gates = Arc::new(build_gate_instances(&graph));
    let spheres = Arc::new(build_sphere_instances(&[(Vec3::ZERO, 2.0)]));
    let input = turret_input();

    let ctx = egui::Context::default();
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 500.0),
        )),
        ..Default::default()
    };
    let mut output = None;
    for frame_index in 0..2 {
        let stars = Arc::clone(&stars);
        let gates = Arc::clone(&gates);
        let spheres = Arc::clone(&spheres);
        let frame_out = ctx.run_ui(raw_input.clone(), |ui| {
            let full = ui.max_rect();
            let (top, bottom) = full.split_top_bottom_at_fraction(0.55);
            let mut camera = Camera3d::new(Vec3::ZERO, 10.0);
            let _ = show_star_map(
                ui,
                top,
                StarMapFrame {
                    graph: &graph,
                    fixed_pulse_seconds: None,
                    camera: &mut camera,
                    selected: Some(0),
                    stars: Arc::clone(&stars),
                    gates: Arc::clone(&gates),
                    route: Arc::clone(&gates),
                    spheres: Arc::clone(&spheres),
                    stamp: 1,
                    gpu_formats: Some(formats),
                    mode: HeatmapMode::Security,
                    picker: None,
                    route_legs: &[(0, 1)],
                    sphere_nodes: &[(0, 2.0)],
                },
            );
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bottom));
            show_polar_envelope(&mut child, "depth_validation", &input, Some(formats));
        });
        // Warmup frame deltas are intentionally not
        // uploaded (the rendered frame re-sends them);
        // clear so the delta drop check stays quiet.
        if frame_index == 0 {
            let mut discarded = frame_out;
            discarded.textures_delta.clear();
        } else {
            output = Some(frame_out);
        }
    }
    let mut output = output.expect("frame ran");

    let mut renderer = render_state.renderer.write();
    for (id, deltas) in output.textures_delta.set.drain() {
        for delta in deltas {
            renderer.update_texture(&render_state.device, &render_state.queue, id, &delta);
        }
    }
    for id in output.textures_delta.free.drain() {
        renderer.free_texture(&id);
    }
    output.textures_delta.clear();

    let screen = eframe::egui_wgpu::ScreenDescriptor {
        pixels_per_point: ctx.pixels_per_point(),
        size_in_pixels: [
            (900.0 * ctx.pixels_per_point()) as u32,
            (500.0 * ctx.pixels_per_point()) as u32,
        ],
    };
    let tessellated = ctx.tessellate(output.shapes.clone(), ctx.pixels_per_point());

    let scope = render_state
        .device
        .push_error_scope(wgpu::ErrorFilter::Validation);
    let mut encoder = render_state
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("depth_validation_encoder"),
        });
    let user_buffers = renderer.update_buffers(
        &render_state.device,
        &render_state.queue,
        &mut encoder,
        &tessellated,
        &screen,
    );
    let color_texture = render_state
        .device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("depth_validation_color"),
            size: wgpu::Extent3d {
                width: screen.size_in_pixels[0],
                height: screen.size_in_pixels[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: render_state.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
    let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());
    let depth_texture = depth.map(|format| {
        render_state
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("depth_validation_depth"),
                size: wgpu::Extent3d {
                    width: screen.size_in_pixels[0],
                    height: screen.size_in_pixels[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
    });
    let depth_view = depth_texture
        .as_ref()
        .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
    {
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("depth_validation_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: depth_view.as_ref().map(|view| {
                    wgpu::RenderPassDepthStencilAttachment {
                        view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }
                }),
                ..Default::default()
            })
            .forget_lifetime();
        renderer.render(&mut pass, &tessellated, &screen);
    }
    render_state.queue.submit(std::iter::chain(
        user_buffers,
        std::iter::once(encoder.finish()),
    ));
    let _ = render_state.device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(std::time::Duration::from_secs(10)),
    });
    drop(renderer);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for error scope");
    let error = runtime.block_on(async move { scope.pop().await });
    error.map(|err| err.to_string())
}

#[test]
fn both_canvases_validate_with_and_without_depth_attachment() {
    if !harness::adapter_available_or_skip("depth validation (P0-1)") {
        return;
    }
    // Live shell shape: Depth32Float attached. This is
    // the combination that aborted the shipped app.
    let live = validation_error_for(Some(DEPTH_FORMAT));
    assert!(
        live.is_none(),
        "validation error with Depth32Float pass: {live:?}"
    );
    // Headless kittest shape: no attachment at all.
    let headless = validation_error_for(None);
    assert!(
        headless.is_none(),
        "validation error with depthless pass: {headless:?}"
    );
}
