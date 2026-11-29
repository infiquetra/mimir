//! WGSL polar damage-application envelope (#640).
//!
//! Renders [`crate::fitting::polar_envelope`] as a heatmap
//! over (range, transversal): on a real frame the fragment
//! shader in `src/ui/shaders/polar_envelope.wgsl` evaluates
//! the formulas per pixel through an `egui_wgpu` paint
//! callback; when no `RenderState` exists (headless
//! `egui_kittest`, any software-only host) the CPU 64x64
//! grid is tessellated into one `epaint::Mesh` instead.
//! Both paths share one heat ramp from [`TOKENS`] and the
//! same axis labels, so the fallback is the same instrument
//! at lower resolution, never a different answer.
//!
//! GPU resources live in `CallbackResources` keyed by this
//! module's types (never global statics), with one uniform
//! buffer per mounted canvas so the draft editor and saved
//! detail can show different weapons in the same frame.
//! The pipeline is `sample_count = 1`, matching egui-wgpu's
//! default single-sample main pass.

use std::collections::HashMap;

use eframe::egui_wgpu;
use eframe::egui_wgpu::wgpu;
use egui::{Color32, Pos2, Rect, Sense, Stroke, Vec2};

use super::GpuFormats;
use crate::fitting::polar_envelope::{
    build_grid, missile_application, turret_application, WeaponParams, GRID_CELLS,
};
use crate::ui::tokens::TOKENS;

/// Contour levels drawn on both render paths.
pub const CONTOUR_LEVELS: [f32; 4] = [0.25, 0.5, 0.75, 0.9];

/// Everything one envelope draw needs. Built by the
/// fittings view from the selected weapon option.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PolarInput {
    pub params: WeaponParams,
    pub target_sig_radius_m: f64,
    pub max_transversal_ms: f64,
    /// Optional range-pin marker in kilometres (#641):
    /// the Combat AAR timeline pins the scrub range on
    /// the envelope's range axis. `None` draws no pin
    /// (fittings view, unrecorded range). Rendered as a
    /// painter overlay line on BOTH the GPU callback and
    /// CPU fallback paths so the marker is identical at
    /// any renderer.
    pub pin_range_km: Option<f64>,
}

/// Screen x of the range pin inside `plot`, or `None`
/// when no usable pin is set. The x axis is linear range
/// across the full plot width (the hover mapping below),
/// so the pin is a clamped linear position; non-finite
/// pins and degenerate axes draw nothing.
pub fn pin_range_x(plot: Rect, axis_max_range_m: f64, pin_range_km: Option<f64>) -> Option<f32> {
    let pin_km = pin_range_km?;
    if !pin_km.is_finite() || !axis_max_range_m.is_finite() || axis_max_range_m <= 0.0 {
        return None;
    }
    let frac = (pin_km * 1000.0 / axis_max_range_m).clamp(0.0, 1.0) as f32;
    Some(plot.left() + frac * plot.width())
}

impl PolarInput {
    /// Application at one (range, transversal) point, for
    /// the hover readout. Pure CPU math on both paths.
    fn application_at(&self, distance_m: f64, transversal_ms: f64) -> f64 {
        match &self.params {
            WeaponParams::Turret(p) => turret_application(
                p,
                distance_m,
                transversal_ms / distance_m.max(1.0),
                self.target_sig_radius_m,
            ),
            WeaponParams::Missile(p) => {
                if distance_m > p.max_range_m {
                    0.0
                } else {
                    missile_application(p, self.target_sig_radius_m, transversal_ms)
                }
            }
        }
    }
}

/// Linear-space token color for the shader uniforms.
/// Gamma rule (#640 repair, for every later wgpu canvas):
/// egui-wgpu prefers a NON-sRGB framebuffer
/// (`Rgba8Unorm`/`Bgra8Unorm`) and writes gamma bytes
/// verbatim, so the shader must linear->sRGB encode at the
/// end of `fs_main` on those targets; on a true sRGB
/// target the hardware encodes instead. The per-frame
/// `target_is_srgb` uniform (from the actual `RenderState`
/// format) selects between them. CPU fallback `Color32`
/// bytes are the ground truth both paths must match.
fn linear(color: Color32) -> [f32; 4] {
    egui::Rgba::from(color).to_array()
}

fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let (ra, rb) = (linear(a), linear(b));
    let mixed = [
        ra[0] + (rb[0] - ra[0]) * t,
        ra[1] + (rb[1] - ra[1]) * t,
        ra[2] + (rb[2] - ra[2]) * t,
        ra[3] + (rb[3] - ra[3]) * t,
    ];
    Color32::from(egui::Rgba::from_rgba_premultiplied(
        mixed[0], mixed[1], mixed[2], mixed[3],
    ))
}

/// The shared heat ramp: no application (dark alert) ->
/// partial (amber) -> full (emerald). Linear-space lerp so
/// the CPU mesh and the WGSL `mix` agree.
pub fn heat_color(value: f32) -> Color32 {
    let t = value.clamp(0.0, 1.0);
    if t < 0.5 {
        mix_color(TOKENS.negative_bg, TOKENS.warning, t * 2.0)
    } else {
        mix_color(TOKENS.warning, TOKENS.positive, (t - 0.5) * 2.0)
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct PolarUniforms {
    mode: u32,
    optimal_m: f32,
    falloff_m: f32,
    tracking: f32,
    signature_resolution: f32,
    explosion_radius_m: f32,
    explosion_velocity_ms: f32,
    damage_reduction_factor: f32,
    missile_max_range_m: f32,
    target_sig_radius_m: f32,
    axis_max_range_m: f32,
    axis_max_transversal_ms: f32,
    color_low: [f32; 4],
    color_mid: [f32; 4],
    color_high: [f32; 4],
    contour_color: [f32; 4],
    target_is_srgb: u32,
    pad0: u32,
    pad1: u32,
    pad2: u32,
}

impl PolarUniforms {
    fn from_input(input: &PolarInput, target_format: wgpu::TextureFormat) -> Self {
        let mut uniforms = Self {
            mode: 0,
            optimal_m: 0.0,
            falloff_m: 0.0,
            tracking: 0.0,
            signature_resolution: 0.0,
            explosion_radius_m: 0.0,
            explosion_velocity_ms: 0.0,
            damage_reduction_factor: 0.0,
            missile_max_range_m: 0.0,
            target_sig_radius_m: input.target_sig_radius_m as f32,
            axis_max_range_m: input.params.axis_max_range_m() as f32,
            axis_max_transversal_ms: input.max_transversal_ms as f32,
            color_low: linear(TOKENS.negative_bg),
            color_mid: linear(TOKENS.warning),
            color_high: linear(TOKENS.positive),
            contour_color: linear(TOKENS.text_primary),
            target_is_srgb: u32::from(target_format.is_srgb()),
            pad0: 0,
            pad1: 0,
            pad2: 0,
        };
        match &input.params {
            WeaponParams::Turret(p) => {
                uniforms.mode = 0;
                uniforms.optimal_m = p.optimal_m as f32;
                uniforms.falloff_m = p.falloff_m as f32;
                uniforms.tracking = p.tracking as f32;
                uniforms.signature_resolution = p.signature_resolution as f32;
            }
            WeaponParams::Missile(p) => {
                uniforms.mode = 1;
                uniforms.explosion_radius_m = p.explosion_radius_m as f32;
                uniforms.explosion_velocity_ms = p.explosion_velocity_ms as f32;
                uniforms.damage_reduction_factor = p.damage_reduction_factor as f32;
                uniforms.missile_max_range_m = p.max_range_m as f32;
            }
        }
        uniforms
    }
}

struct CanvasBuffers {
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct PolarResources {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    canvases: HashMap<u64, CanvasBuffers>,
    /// Formats this pipeline was baked for, keyed by
    /// (color, depth) (#645 repair, P0-1).
    formats: GpuFormats,
}

impl PolarResources {
    fn new(device: &wgpu::Device, formats: GpuFormats) -> Self {
        let target_format = formats.color;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("polar_envelope"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/polar_envelope.wgsl").into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("polar_envelope_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("polar_envelope_pipeline_layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("polar_envelope_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            // Match the egui pass depth exactly (#645
            // repair, P0-1): the fullscreen envelope quad
            // neither tests nor writes depth semantically,
            // so `Always` + no writes when an attachment
            // exists (live Depth32Float), `None` without
            // one (kittest).
            depth_stencil: formats.depth.map(|format| wgpu::DepthStencilState {
                format,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });
        Self {
            pipeline,
            bind_group_layout,
            canvases: HashMap::new(),
            formats,
        }
    }

    fn buffers(&mut self, device: &wgpu::Device, key: u64) -> &CanvasBuffers {
        self.canvases.entry(key).or_insert_with(|| {
            let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("polar_envelope_uniforms"),
                size: std::mem::size_of::<PolarUniforms>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("polar_envelope_bind_group"),
                layout: &self.bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buffer.as_entire_binding(),
                }],
            });
            CanvasBuffers {
                uniform_buffer,
                bind_group,
            }
        })
    }
}

struct PolarCallback {
    key: u64,
    formats: GpuFormats,
    uniforms: PolarUniforms,
}

impl egui_wgpu::CallbackTrait for PolarCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        // Recreate the pipeline when the frame's actual
        // (color, depth) formats change (surface
        // reconfigure): a pipeline baked for other
        // formats would fail validation, and its gamma
        // path would be wrong.
        let stale = callback_resources
            .get::<PolarResources>()
            .is_some_and(|resources| resources.formats != self.formats);
        if stale || !callback_resources.contains::<PolarResources>() {
            tracing::debug!(
                "[FITTING] polar pipeline (re)created target_is_srgb={} depth={:?}",
                self.formats.color.is_srgb(),
                self.formats.depth
            );
            callback_resources.insert(PolarResources::new(device, self.formats));
        }
        if let Some(resources) = callback_resources.get_mut::<PolarResources>() {
            let buffer = resources.buffers(device, self.key).uniform_buffer.clone();
            queue.write_buffer(&buffer, 0, bytemuck::bytes_of(&self.uniforms));
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<PolarResources>() else {
            return;
        };
        let Some(canvas) = resources.canvases.get(&self.key) else {
            return;
        };
        render_pass.set_pipeline(&resources.pipeline);
        render_pass.set_bind_group(0, &canvas.bind_group, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

/// Draw the CPU fallback heatmap as one vertex-colored mesh
/// plus per-column contour polylines at [`CONTOUR_LEVELS`].
fn paint_cpu_heatmap(painter: &egui::Painter, plot: Rect, input: &PolarInput) {
    let grid = build_grid(
        &input.params,
        input.target_sig_radius_m,
        input.max_transversal_ms,
    );
    let cell_w = plot.width() / GRID_CELLS as f32;
    let cell_h = plot.height() / GRID_CELLS as f32;
    let mut mesh = egui::Mesh::default();
    for iy in 0..GRID_CELLS {
        // Grid row 0 is the lowest transversal; screen y is
        // inverted so transversal grows upward like the WGSL.
        let y_top = plot.bottom() - (iy as f32 + 1.0) * cell_h;
        for ix in 0..GRID_CELLS {
            let color = heat_color(grid.value_at(ix, iy));
            let x_left = plot.left() + ix as f32 * cell_w;
            let base = mesh.vertices.len() as u32;
            for pos in [
                Pos2::new(x_left, y_top),
                Pos2::new(x_left + cell_w, y_top),
                Pos2::new(x_left + cell_w, y_top + cell_h),
                Pos2::new(x_left, y_top + cell_h),
            ] {
                mesh.vertices.push(egui::epaint::Vertex {
                    pos,
                    uv: egui::epaint::WHITE_UV,
                    color,
                });
            }
            mesh.indices
                .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    painter.add(egui::Shape::mesh(mesh));

    // Contour polylines: per column, the transversal where
    // application crosses the level (first crossing upward).
    let stroke = Stroke::new(TOKENS.polar_contour_stroke, TOKENS.text_primary);
    for level in CONTOUR_LEVELS {
        let mut previous: Option<Pos2> = None;
        for ix in 0..GRID_CELLS {
            let mut crossing: Option<f32> = None;
            for iy in 1..GRID_CELLS {
                let (below, above) = (grid.value_at(ix, iy - 1), grid.value_at(ix, iy));
                if (below - level) * (above - level) <= 0.0 && below != above {
                    let frac = (level - below) / (above - below);
                    crossing = Some((iy as f32 - 1.0 + frac + 0.5) / GRID_CELLS as f32);
                    break;
                }
            }
            let point = crossing.map(|frac| {
                Pos2::new(
                    plot.left() + (ix as f32 + 0.5) * cell_w,
                    plot.bottom() - frac * plot.height(),
                )
            });
            if let (Some(a), Some(b)) = (previous, point) {
                painter.line_segment([a, b], stroke);
            }
            previous = point;
        }
    }
}

/// Show the polar envelope canvas. `id_salt` must be stable
/// per mounted canvas (it keys the GPU uniform buffer).
/// `gpu_format` carries the frame's actual color + depth
/// formats when a GPU frame is available, `None` for the
/// CPU fallback.
pub fn show_polar_envelope(
    ui: &mut egui::Ui,
    id_salt: &str,
    input: &PolarInput,
    gpu_format: Option<GpuFormats>,
) {
    let width = ui.available_width();
    let (outer, response) =
        ui.allocate_exact_size(Vec2::new(width, TOKENS.polar_height), Sense::hover());
    let plot = Rect::from_min_max(
        Pos2::new(outer.left() + TOKENS.polar_axis_pad_left, outer.top()),
        Pos2::new(outer.right(), outer.bottom() - TOKENS.polar_axis_pad_bottom),
    );
    let painter = ui.painter();
    painter.rect_filled(plot, 0.0, TOKENS.bg_abyss);
    let max_range_km = (input.params.axis_max_range_m() / 1000.0) as f32;
    match gpu_format {
        Some(formats) => {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            ("polar_envelope", id_salt).hash(&mut hasher);
            let key = hasher.finish();
            let callback = egui_wgpu::Callback::new_paint_callback(
                plot,
                PolarCallback {
                    key,
                    formats,
                    uniforms: PolarUniforms::from_input(input, formats.color),
                },
            );
            painter.add(callback);
        }
        None => paint_cpu_heatmap(painter, plot, input),
    }
    painter.rect_stroke(
        plot,
        0.0,
        Stroke::new(TOKENS.polar_contour_stroke, TOKENS.stroke_hairline),
        egui::StrokeKind::Inside,
    );
    // Range pin (#641): one brass vertical at the pinned
    // range, painted after the heatmap/callback shape so
    // it lands on top on both render paths.
    if let Some(pin_x) = pin_range_x(plot, input.params.axis_max_range_m(), input.pin_range_km) {
        painter.line_segment(
            [
                Pos2::new(pin_x, plot.top()),
                Pos2::new(pin_x, plot.bottom()),
            ],
            Stroke::new(TOKENS.polar_contour_stroke, TOKENS.brass_sight),
        );
        if let Some(pin_km) = input.pin_range_km {
            painter.text(
                Pos2::new(pin_x, plot.top() + TOKENS.spacing_item_y),
                egui::Align2::CENTER_TOP,
                format!("{pin_km:.1} km"),
                TOKENS.typography.mono_font(),
                TOKENS.brass_sight,
            );
        }
    }
    let font = TOKENS.typography.small_font();
    painter.text(
        Pos2::new(plot.right(), outer.bottom()),
        egui::Align2::RIGHT_BOTTOM,
        format!("{max_range_km:.0} km"),
        font.clone(),
        TOKENS.text_muted,
    );
    painter.text(
        Pos2::new(plot.left(), outer.bottom()),
        egui::Align2::LEFT_BOTTOM,
        "Range",
        font.clone(),
        TOKENS.text_muted,
    );
    painter.text(
        Pos2::new(outer.left(), plot.top()),
        egui::Align2::LEFT_TOP,
        format!("{:.0}", input.max_transversal_ms),
        font.clone(),
        TOKENS.text_muted,
    );
    painter.text(
        Pos2::new(outer.left(), plot.bottom()),
        egui::Align2::LEFT_BOTTOM,
        "m/s",
        font,
        TOKENS.text_muted,
    );
    // Hover readout from the same pure formulas.
    if let Some(pos) = response.hover_pos() {
        if plot.contains(pos) {
            let range_m = f64::from((pos.x - plot.left()) / plot.width().max(1.0))
                * input.params.axis_max_range_m();
            let transversal = f64::from((plot.bottom() - pos.y) / plot.height().max(1.0))
                * input.max_transversal_ms;
            let applied = input.application_at(range_m, transversal);
            painter.text(
                Pos2::new(
                    plot.left() + TOKENS.spacing_item_x,
                    plot.top() + TOKENS.spacing_item_y,
                ),
                egui::Align2::LEFT_TOP,
                format!(
                    "{:.1} km, {:.0} m/s: {:.0}%",
                    range_m / 1000.0,
                    transversal,
                    applied * 100.0
                ),
                TOKENS.typography.mono_font(),
                TOKENS.text_primary,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitting::polar_envelope::{MissileParams, TurretParams};

    #[test]
    fn polar_wgpu_shader_valid() {
        // Parse and validate the REAL shipped shader file (the
        // same source `include_str!` feeds the pipeline).
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/ui/shaders/polar_envelope.wgsl"
        );
        let source = std::fs::read_to_string(path).expect("shipped polar shader");
        assert_eq!(source, include_str!("../shaders/polar_envelope.wgsl"));
        let module = naga::front::wgsl::parse_str(&source).expect("WGSL must parse");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        validator.validate(&module).expect("WGSL must validate");
        // Entry points the pipeline names must exist.
        let names: Vec<&str> = module
            .entry_points
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert!(names.contains(&"vs_main"), "{names:?}");
        assert!(names.contains(&"fs_main"), "{names:?}");
    }

    #[test]
    fn uniforms_mirror_cpu_params_for_both_modes() {
        let turret_input = PolarInput {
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
        let uniforms = PolarUniforms::from_input(&turret_input, wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(uniforms.mode, 0);
        // Unorm gamma framebuffer: shader must encode.
        assert_eq!(uniforms.target_is_srgb, 0);
        assert_eq!(
            PolarUniforms::from_input(&turret_input, wgpu::TextureFormat::Rgba8UnormSrgb)
                .target_is_srgb,
            1
        );
        assert_eq!(uniforms.tracking, 400.0);
        assert_eq!(uniforms.signature_resolution, 40_000.0);
        assert_eq!(uniforms.axis_max_range_m, 20_000.0);

        let missile_input = PolarInput {
            params: WeaponParams::Missile(MissileParams {
                explosion_radius_m: 100.0,
                explosion_velocity_ms: 100.0,
                damage_reduction_factor: 0.5,
                max_range_m: 50_000.0,
            }),
            ..turret_input
        };
        let uniforms = PolarUniforms::from_input(&missile_input, wgpu::TextureFormat::Bgra8Unorm);
        assert_eq!(uniforms.mode, 1);
        assert_eq!(uniforms.missile_max_range_m, 50_000.0);
        // Uniform block layout: 12 scalars + 4 vec4 + the
        // gamma flag vec4 slot = 128 bytes, 16-aligned.
        assert_eq!(std::mem::size_of::<PolarUniforms>(), 128);
    }

    /// GPU frame cost, measured not claimed (#640 repair):
    /// times the real callback's prepare + paint + submit
    /// on whatever adapter this host exposes (Lavapipe
    /// software Vulkan in Linux CI). The bound is generous
    /// software-raster headroom, NOT the issue's 1.5 ms /
    /// 8.3 ms p95 stop condition, which needs a Metal
    /// window this host cannot provide (recorded as
    /// unverified in DECISIONS). No adapter locally skips;
    /// on CI=true a missing adapter fails loudly, mirroring
    /// `harness::adapter_available_or_skip`.
    #[test]
    fn polar_gpu_callback_frame_cost_measured_on_adapter() {
        use egui_wgpu::CallbackTrait as _;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let Some((device, queue)) = runtime.block_on(async {
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends.remove(wgpu::Backends::BROWSER_WEBGPU);
            let instance = wgpu::Instance::new(descriptor);
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions::default())
                .await
                .ok()?;
            adapter
                .request_device(&wgpu::DeviceDescriptor::default())
                .await
                .ok()
        }) else {
            assert!(
                std::env::var("CI").is_err() || std::env::var("CI").is_ok_and(|v| v != "true"),
                "[FITTING] CI=true but no wgpu adapter for polar frame-cost measurement"
            );
            eprintln!("[FITTING] no wgpu adapter; polar frame-cost measurement skipped locally");
            return;
        };
        let format = wgpu::TextureFormat::Rgba8Unorm;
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
        let callback = PolarCallback {
            key: 640,
            formats: GpuFormats {
                color: format,
                depth: None,
            },
            uniforms: PolarUniforms::from_input(&input, format),
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("polar_frame_cost_target"),
            size: wgpu::Extent3d {
                width: 856,
                height: 238,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [856, 238],
            pixels_per_point: 1.0,
        };
        let mut resources = egui_wgpu::CallbackResources::default();
        let info = || egui::PaintCallbackInfo {
            viewport: Rect::from_min_size(Pos2::ZERO, Vec2::new(856.0, 238.0)),
            clip_rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(856.0, 238.0)),
            pixels_per_point: 1.0,
            screen_size_px: [856, 238],
        };
        let iterations = 30u32;
        let started = std::time::Instant::now();
        for _ in 0..iterations {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("polar_frame_cost"),
            });
            let user_buffers =
                callback.prepare(&device, &queue, &screen, &mut encoder, &mut resources);
            {
                let mut pass = encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("polar_frame_cost_pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                            depth_slice: None,
                        })],
                        ..Default::default()
                    })
                    .forget_lifetime();
                callback.paint(info(), &mut pass, &resources);
            }
            queue.submit(user_buffers.into_iter().chain([encoder.finish()]));
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: Some(std::time::Duration::from_secs(10)),
                })
                .expect("polar frame-cost poll");
        }
        let per_frame = started.elapsed() / iterations;
        eprintln!(
            "[FITTING] polar GPU prepare+paint+submit measured {per_frame:?}/frame over {iterations} frames on this adapter (Metal unverified)"
        );
        assert!(
            per_frame < std::time::Duration::from_millis(100),
            "polar GPU frame cost {per_frame:?} exceeds the generous software-adapter bound"
        );
    }

    #[test]
    fn range_pin_maps_linearly_onto_the_range_axis() {
        // #641 repair (P2-7): the scrub range pin is a
        // position on the same linear range axis the
        // hover readout uses; absent/degenerate pins
        // draw nothing instead of a misleading marker.
        let plot = Rect::from_min_max(Pos2::new(100.0, 10.0), Pos2::new(300.0, 110.0));
        assert_eq!(pin_range_x(plot, 50_000.0, None), None);
        assert_eq!(pin_range_x(plot, 50_000.0, Some(0.0)), Some(100.0));
        assert_eq!(pin_range_x(plot, 50_000.0, Some(25.0)), Some(200.0));
        assert_eq!(pin_range_x(plot, 50_000.0, Some(50.0)), Some(300.0));
        // Beyond-axis pins clamp to the edge, never off-canvas.
        assert_eq!(pin_range_x(plot, 50_000.0, Some(500.0)), Some(300.0));
        assert_eq!(pin_range_x(plot, 50_000.0, Some(-5.0)), Some(100.0));
        assert_eq!(pin_range_x(plot, 50_000.0, Some(f64::NAN)), None);
        assert_eq!(pin_range_x(plot, 0.0, Some(10.0)), None);
    }

    #[test]
    fn heat_ramp_endpoints_are_tokens() {
        assert_eq!(heat_color(0.0), TOKENS.negative_bg);
        assert_eq!(heat_color(0.5), TOKENS.warning);
        assert_eq!(heat_color(1.0), TOKENS.positive);
        assert_eq!(heat_color(2.0), TOKENS.positive);
        assert_eq!(heat_color(-1.0), TOKENS.negative_bg);
    }
}
