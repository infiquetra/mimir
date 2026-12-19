//! WGSL polar damage-application envelope (#640).
//!
//! Renders [`crate::fitting::polar_envelope`] as a circular
//! range and bearing dial in Fittings and a Cartesian chart
//! with a recorded range pin in Combat AAR. Both projections
//! use the same weapon formulas in an `egui_wgpu` callback
//! or a tessellated CPU mesh when no `RenderState` exists.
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
const PIN_LABEL_INSET: f32 = 4.0;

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

/// Keep the label inside the frame without shifting the range marker.
/// If the text cannot fit, preserve the left inset.
fn pin_label_left_x(plot: Rect, pin_x: f32, label_width: f32, inset: f32) -> f32 {
    let min_left = plot.left() + inset;
    let max_left = (plot.right() - inset - label_width).max(min_left);
    (pin_x - label_width * 0.5).clamp(min_left, max_left)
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

    fn for_dial(input: &PolarInput, target_format: wgpu::TextureFormat) -> Self {
        let mut uniforms = Self::from_input(input, target_format);
        // The lowest band is the painted dial backdrop. The remaining four
        // bands fit the same color slots the Cartesian ramp and contours use.
        let [_, (_, low, _), (_, mid, _), (_, high, _), (_, peak, _)] = DIAL_BANDS;
        uniforms.color_low = linear(low);
        uniforms.color_mid = linear(mid);
        uniforms.color_high = linear(high);
        uniforms.contour_color = linear(peak);
        uniforms
    }
}

struct CanvasBuffers {
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PolarProjection {
    Cartesian,
    Dial,
}

const POLAR_SHADER: &str = concat!(
    include_str!("../shaders/polar_envelope.wgsl"),
    r#"
@fragment
fn fs_dial(input: VertexOut) -> @location(0) vec4<f32> {
    let offset = input.uv * 2.0 - vec2<f32>(1.0);
    let radius = length(offset);
    if (radius > 1.0) {
        discard;
    }

    let distance_m = radius * u.axis_max_range_m;
    let speed_ms = sane(u.axis_max_transversal_ms);
    var application = 0.0;
    if (u.mode == 0u) {
        // abs(y) / radius is abs(sin(bearing)) measured from the line of sight.
        let transversal_ms = speed_ms * abs(offset.y) / max(radius, 1e-6);
        let angular = transversal_ms / max(distance_m, 1.0);
        application = expected_hit_multiplier(turret_chance_to_hit(distance_m, angular));
    } else if (distance_m <= u.missile_max_range_m) {
        application = missile_application(speed_ms);
    }

    // Leave the opaque dial backdrop visible below 25% application.
    if (application < 0.25) {
        discard;
    }
    var color = u.color_low;
    if (application >= 0.90) {
        color = u.contour_color;
    } else if (application >= 0.75) {
        color = u.color_high;
    } else if (application >= 0.50) {
        color = u.color_mid;
    }
    if (u.target_is_srgb == 1u) {
        return color;
    }
    return vec4<f32>(gamma_from_linear_rgb(color.rgb), color.a);
}
"#
);

#[derive(Default)]
struct PolarPipelines(HashMap<PolarProjection, PolarResources>);

struct PolarResources {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    canvases: HashMap<u64, CanvasBuffers>,
    /// Formats this pipeline was baked for, keyed by
    /// (color, depth) (#645 repair, P0-1).
    formats: GpuFormats,
}

impl PolarResources {
    fn new(device: &wgpu::Device, formats: GpuFormats, projection: PolarProjection) -> Self {
        let target_format = formats.color;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("polar_envelope"),
            source: wgpu::ShaderSource::Wgsl(POLAR_SHADER.into()),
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
                entry_point: Some(match projection {
                    PolarProjection::Cartesian => "fs_main",
                    PolarProjection::Dial => "fs_dial",
                }),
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
    projection: PolarProjection,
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
        if !callback_resources.contains::<PolarPipelines>() {
            callback_resources.insert(PolarPipelines::default());
        }
        let Some(pipelines) = callback_resources.get_mut::<PolarPipelines>() else {
            return Vec::new();
        };
        let stale = pipelines
            .0
            .get(&self.projection)
            .is_none_or(|resources| resources.formats != self.formats);
        if stale {
            tracing::debug!(
                "[FITTING] polar {:?} pipeline created target_is_srgb={} depth={:?}",
                self.projection,
                self.formats.color.is_srgb(),
                self.formats.depth
            );
            pipelines.0.insert(
                self.projection,
                PolarResources::new(device, self.formats, self.projection),
            );
        }
        if let Some(resources) = pipelines.0.get_mut(&self.projection) {
            let buffer = &resources.buffers(device, self.key).uniform_buffer;
            queue.write_buffer(buffer, 0, bytemuck::bytes_of(&self.uniforms));
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(resources) = callback_resources
            .get::<PolarPipelines>()
            .and_then(|pipelines| pipelines.0.get(&self.projection))
        else {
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
                    projection: PolarProjection::Cartesian,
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
            let galley = painter.layout_no_wrap(
                format!("{pin_km:.1} km"),
                TOKENS.typography.mono_font(),
                TOKENS.brass_sight,
            );
            let label_x = pin_label_left_x(plot, pin_x, galley.size().x, PIN_LABEL_INSET);
            painter.galley(
                Pos2::new(label_x, plot.top() + TOKENS.spacing_item_y),
                galley,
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

const DIAL_BEARING_CELLS: usize = 128;
const DIAL_BANDS: [(f64, Color32, &str); 5] = [
    (0.0, TOKENS.negative_bg, "<25%"),
    (0.25, TOKENS.warning_bg, "25–<50%"),
    (0.50, TOKENS.brass_sight, "50–<75%"),
    (0.75, TOKENS.positive_bg, "75–<90%"),
    (0.90, TOKENS.positive, "≥90%"),
];

fn dial_band(application: f64) -> Option<Color32> {
    DIAL_BANDS[1..]
        .iter()
        .rev()
        .find_map(|(threshold, color, _)| (application >= *threshold).then_some(*color))
}

fn dial_target_speed(input: &PolarInput) -> f64 {
    let speed_ms = input.max_transversal_ms;
    if speed_ms.is_finite() {
        speed_ms.max(0.0)
    } else {
        0.0
    }
}

fn dial_effective_speed(input: &PolarInput, sine_bearing: f64) -> f64 {
    let speed_ms = dial_target_speed(input);
    match input.params {
        WeaponParams::Turret(_) => speed_ms * sine_bearing.abs(),
        WeaponParams::Missile(_) => speed_ms,
    }
}

fn dial_direction(bearing: f64) -> Vec2 {
    Vec2::new(bearing.cos() as f32, -(bearing.sin() as f32))
}

fn paint_cpu_dial(painter: &egui::Painter, plot: Rect, input: &PolarInput) {
    let center = plot.center();
    let radius = plot.width() * 0.5;
    let max_range_m = input.params.axis_max_range_m();
    let bearing_step = std::f64::consts::TAU / DIAL_BEARING_CELLS as f64;
    let mut mesh = egui::Mesh::default();
    for sector in 0..DIAL_BEARING_CELLS {
        let angle = sector as f64 * bearing_step;
        let start = dial_direction(angle);
        let end = dial_direction(angle + bearing_step);
        let speed_ms = dial_effective_speed(input, (angle + bearing_step * 0.5).sin());
        for ring in 0..GRID_CELLS {
            let inner = ring as f32 / GRID_CELLS as f32;
            let outer = (ring + 1) as f32 / GRID_CELLS as f32;
            let distance_m = max_range_m * f64::from((inner + outer) * 0.5);
            let Some(color) = dial_band(input.application_at(distance_m, speed_ms)) else {
                continue;
            };
            let base = mesh.vertices.len() as u32;
            for offset in [start * inner, start * outer, end * outer, end * inner] {
                mesh.colored_vertex(center + offset * radius, color);
            }
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base, base + 2, base + 3);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn paint_dial_legend(painter: &egui::Painter, outer: Rect) {
    let font = TOKENS.typography.small_font();
    let labels = DIAL_BANDS.map(|(_, color, label)| {
        (
            color,
            painter.layout_no_wrap(label.to_owned(), font.clone(), TOKENS.text_muted),
        )
    });
    let swatch_size = TOKENS.spacing_item_x;
    let gap = TOKENS.spacing_item_x * 0.5;
    let label_width: f32 = labels
        .iter()
        .map(|(_, label)| swatch_size + gap + label.size().x)
        .sum();
    let gaps = (labels.len() - 1) as f32;
    let spacing = ((outer.width() - label_width) / gaps).clamp(0.0, TOKENS.spacing_item_x);
    let width = label_width + spacing * gaps;
    let mut x = outer.center().x - width * 0.5;
    for (color, label) in labels {
        let y = outer.bottom() - label.size().y * 0.5;
        let swatch = Rect::from_center_size(
            Pos2::new(x + swatch_size * 0.5, y),
            Vec2::splat(swatch_size),
        );
        painter.rect_filled(swatch, 1.0, color);
        painter.rect_stroke(
            swatch,
            1.0,
            Stroke::new(TOKENS.polar_contour_stroke, TOKENS.stroke_strong),
            egui::StrokeKind::Outside,
        );
        x += swatch_size + gap;
        let label_size = label.size();
        painter.galley(
            Pos2::new(x, outer.bottom() - label_size.y),
            label,
            TOKENS.text_muted,
        );
        x += label_size.x + spacing;
    }
}

fn paint_dial_label(
    painter: &egui::Painter,
    pos: Pos2,
    anchor: egui::Align2,
    label: String,
    font: egui::FontId,
) {
    let galley = painter.layout_no_wrap(label, font, TOKENS.text_primary);
    let rect = anchor.anchor_size(pos, galley.size());
    painter.rect_filled(rect.expand2(Vec2::new(3.0, 0.0)), 2.0, TOKENS.bg_abyss);
    painter.galley(rect.min, galley, TOKENS.text_primary);
}

/// Draw the fitting damage dial. Radius is range, and bearing is the target's
/// direction of travel relative to the line of sight. For this projection,
/// `input.max_transversal_ms` supplies the target's full speed.
pub fn show_polar_dial(
    ui: &mut egui::Ui,
    id_salt: &str,
    input: &PolarInput,
    gpu_format: Option<GpuFormats>,
    height: f32,
) {
    let (outer, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    if !ui.is_rect_visible(outer) {
        return;
    }
    let painter = ui.painter().with_clip_rect(outer);
    let turret = matches!(input.params, WeaponParams::Turret(_));
    let label_font = TOKENS.typography.small_font();
    let label_row = painter.fonts_mut(|fonts| fonts.row_height(&label_font));
    let top_space = if turret { label_row } else { 0.0 };
    let room = Rect::from_min_max(
        outer.min + Vec2::new(TOKENS.spacing_item_x, top_space + TOKENS.spacing_item_y),
        outer.max - Vec2::new(TOKENS.spacing_item_x, label_row + TOKENS.spacing_item_y),
    );
    let diameter = room.width().min(room.height());
    if diameter <= 0.0 {
        return;
    }
    let center = room.center();
    let plot = Rect::from_center_size(center, Vec2::splat(diameter));
    let radius = diameter * 0.5;
    let max_range_km = input.params.axis_max_range_m() / 1000.0;
    let bearing_hint = if turret {
        "Horizontal motion is along the line of sight. Vertical motion is across it."
    } else {
        "Missile application uses the full target speed at every bearing."
    };
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Image,
            true,
            format!("Damage application dial, outer range {max_range_km:.0} km. {bearing_hint}"),
        )
    });

    painter.rect_filled(outer, 0.0, TOKENS.bg_abyss);
    painter.circle_filled(center, radius, DIAL_BANDS[0].1);
    match gpu_format {
        Some(formats) => {
            painter.add(egui_wgpu::Callback::new_paint_callback(
                plot,
                PolarCallback {
                    key: ui.make_persistent_id(("polar_dial", id_salt)).value(),
                    formats,
                    uniforms: PolarUniforms::for_dial(input, formats.color),
                    projection: PolarProjection::Dial,
                },
            ));
        }
        None => paint_cpu_dial(&painter, plot, input),
    }

    let stroke = Stroke::new(TOKENS.polar_contour_stroke, TOKENS.stroke_strong);
    if turret {
        painter.hline(plot.x_range(), center.y, stroke);
        painter.vline(center.x, plot.y_range(), stroke);
        painter.text(
            Pos2::new(center.x, plot.top() - TOKENS.spacing_item_y * 0.5),
            egui::Align2::CENTER_BOTTOM,
            "Across line of sight",
            label_font.clone(),
            TOKENS.text_muted,
        );
        paint_dial_label(
            &painter,
            Pos2::new(plot.right() - TOKENS.spacing_item_x, center.y),
            egui::Align2::RIGHT_CENTER,
            "Along".to_owned(),
            label_font,
        );
    }
    for ring in 1..=3 {
        let fraction = ring as f32 / 3.0;
        let range_km = max_range_km * f64::from(fraction);
        let ring_radius = radius * fraction;
        painter.circle_stroke(center, ring_radius, stroke);
        if ring == 3 || radius / 3.0 >= label_row * 1.5 {
            let label = if ring == 3 {
                format!("{max_range_km:.0} km")
            } else {
                format!("{range_km:.1} km")
            };
            let label_pos = center + dial_direction(std::f64::consts::FRAC_PI_4) * ring_radius;
            paint_dial_label(
                &painter,
                label_pos,
                egui::Align2::CENTER_CENTER,
                label,
                TOKENS.typography.mono_font(),
            );
        }
    }
    paint_dial_legend(&painter, outer);

    if let Some(pos) = response.hover_pos() {
        let offset = pos - center;
        let distance_px = offset.length();
        if distance_px <= radius {
            let distance_m = f64::from(distance_px / radius) * input.params.axis_max_range_m();
            let speed_ms = dial_effective_speed(input, f64::from(offset.y / distance_px.max(1e-6)));
            let application = input.application_at(distance_m, speed_ms) * 100.0;
            let range_km = distance_m / 1000.0;
            let readout = if turret {
                let bearing = (-offset.y)
                    .atan2(offset.x)
                    .to_degrees()
                    .round()
                    .rem_euclid(360.0);
                format!("{range_km:.1} km · {bearing:.0}°\n{speed_ms:.0} m/s transversal · {application:.1}% applied")
            } else {
                format!(
                    "{range_km:.1} km\n{speed_ms:.0} m/s target speed · {application:.1}% applied"
                )
            };
            painter.circle_filled(pos, TOKENS.spacing_item_y * 0.5, TOKENS.cyan_telemetry);
            response.on_hover_text_at_pointer(readout);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fitting::polar_envelope::{MissileParams, TurretParams};
    use egui_kittest::{kittest::Queryable, Harness};

    fn dial_turret() -> PolarInput {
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

    #[test]
    fn polar_dial_exposes_range_and_bearing_accessibly() {
        let mut harness = Harness::builder()
            .with_size(Vec2::new(300.0, 240.0))
            .build_ui_state(
                |ui, input| show_polar_dial(ui, "dial", input, None, 220.0),
                dial_turret(),
            );
        harness.run_steps(2);
        harness.get_by_label(
            "Damage application dial, outer range 20 km. Horizontal motion is along the line of sight. Vertical motion is across it.",
        );
        let texts: Vec<_> = harness
            .output()
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => {
                    let bounds = text.visual_bounding_rect();
                    assert!(bounds.left() >= clipped.clip_rect.left());
                    assert!(bounds.right() <= clipped.clip_rect.right());
                    Some(text.galley.text())
                }
                _ => None,
            })
            .collect();
        for label in [
            "6.7 km",
            "13.3 km",
            "20 km",
            "Across line of sight",
            "Along",
            "<25%",
            "25–<50%",
            "50–<75%",
            "75–<90%",
            "≥90%",
        ] {
            assert!(texts.contains(&label), "missing dial label {label}");
        }
    }

    #[test]
    fn polar_dial_cpu_and_gpu_render_matching_bands() {
        let _gpu_guard = crate::ui::canvases::lock_wgpu_test();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let adapter_available = runtime.block_on(async {
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends.remove(wgpu::Backends::BROWSER_WEBGPU);
            let instance = wgpu::Instance::new(descriptor);
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                instance.request_adapter(&wgpu::RequestAdapterOptions::default()),
            )
            .await
            .is_ok_and(|result| result.is_ok())
        });
        if !adapter_available {
            assert!(
                !std::env::var("CI").is_ok_and(|value| value == "true"),
                "CI needs a wgpu adapter for fitting dial pixel parity"
            );
            eprintln!("[FITTING] no wgpu adapter; fitting dial pixel parity skipped locally");
            return;
        }

        let formats = GpuFormats {
            color: wgpu::TextureFormat::Rgba8Unorm,
            depth: None,
        };
        let turret = dial_turret();
        let missile = PolarInput {
            params: WeaponParams::Missile(MissileParams {
                explosion_radius_m: 100.0,
                explosion_velocity_ms: 100.0,
                damage_reduction_factor: 0.5,
                max_range_m: 50_000.0,
            }),
            ..turret
        };
        let mut harness = Harness::builder()
            .with_size(Vec2::new(640.0, 480.0))
            .build_ui_state(
                move |ui, _| {
                    for (id, input) in [("turret", &turret), ("missile", &missile)] {
                        ui.columns(2, |columns| {
                            show_polar_dial(&mut columns[0], id, input, None, 220.0);
                            show_polar_dial(&mut columns[1], id, input, Some(formats), 220.0);
                        });
                    }
                },
                (),
            );
        harness.run_steps(2);
        let image = harness.render().expect("render fitting dials");
        let outer_rings: Vec<_> = harness
            .output()
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Circle(circle)
                    if circle.radius > 75.0 && circle.stroke.width > 0.0 =>
                {
                    Some(circle)
                }
                _ => None,
            })
            .collect();
        assert_eq!(outer_rings.len(), 4);
        // Sample away from band and reticle edges. The missile's full speed puts
        // application below 25% even when its trajectory is along the line of sight.
        for (index, ring) in outer_rings.into_iter().enumerate() {
            let colors = if index < 2 {
                [
                    TOKENS.positive,
                    TOKENS.warning_bg,
                    TOKENS.brass_sight,
                    TOKENS.positive_bg,
                ]
            } else {
                [TOKENS.negative_bg; 4]
            };
            for (offset, token) in [
                (Vec2::new(-0.37, 0.025), colors[0]),
                (Vec2::new(-0.025, 0.39), colors[1]),
                (Vec2::new(-0.28, 0.28), colors[2]),
                (Vec2::new(-0.35, 0.20), colors[3]),
                (Vec2::new(-0.075, 0.18), TOKENS.negative_bg),
                (Vec2::new(-0.85, -0.85), TOKENS.bg_abyss),
            ] {
                let pos = ring.center + offset * ring.radius;
                let pixel = image.get_pixel(pos.x as u32, pos.y as u32).0;
                for (actual, expected) in pixel.into_iter().zip(token.to_array()) {
                    assert!(
                        actual.abs_diff(expected) <= 2,
                        "dial {index} at {offset:?} used {pixel:?} instead of {token:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn polar_wgpu_shader_valid() {
        let module = naga::front::wgsl::parse_str(POLAR_SHADER).expect("WGSL must parse");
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
        assert!(names.contains(&"fs_dial"), "{names:?}");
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
        let _gpu_guard = crate::ui::canvases::lock_wgpu_test();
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
            projection: PolarProjection::Cartesian,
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
    fn pin_label_centers_when_possible_and_clamps_at_both_edges() {
        let plot = Rect::from_min_size(Pos2::new(100.0, 0.0), Vec2::new(300.0, 100.0));
        for (km, expected_left) in [(28.5, 346.0), (30.0, 346.0), (0.0, 104.0), (15.0, 225.0)] {
            let pin_x = pin_range_x(plot, 30_000.0, Some(km)).unwrap();
            assert_eq!(
                pin_label_left_x(plot, pin_x, 50.0, PIN_LABEL_INSET),
                expected_left
            );
        }
        let narrow = Rect::from_min_size(plot.min, Vec2::new(40.0, 100.0));
        assert_eq!(
            pin_label_left_x(narrow, narrow.right(), 50.0, PIN_LABEL_INSET),
            104.0
        );
    }

    #[test]
    fn polar_envelope_insets_the_brass_label_without_moving_the_pin() {
        let ctx = egui::Context::default();
        for (width, km) in [
            (320.0, 28.5),
            (320.0, 30.0),
            (320.0, 0.0),
            (320.0, 15.0),
            (72.0, 28.5),
            (24.0, 30.0),
        ] {
            let input = PolarInput {
                params: WeaponParams::Missile(MissileParams {
                    explosion_radius_m: 100.0,
                    explosion_velocity_ms: 100.0,
                    damage_reduction_factor: 0.5,
                    max_range_m: 30_000.0,
                }),
                target_sig_radius_m: 40.0,
                max_transversal_ms: 3_000.0,
                pin_range_km: Some(km),
            };
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width + TOKENS.polar_axis_pad_left);
                show_polar_envelope(ui, "pin", &input, None);
            });
            output.textures_delta.clear();
            let mut plot = None;
            let mut line = None;
            let mut label = None;
            for shape in &output.shapes {
                match &shape.shape {
                    egui::Shape::Rect(r) if r.stroke.color == TOKENS.stroke_hairline => {
                        plot = Some(r.rect);
                    }
                    egui::Shape::LineSegment { points, stroke }
                        if stroke.color == TOKENS.brass_sight =>
                    {
                        line = Some(*points);
                    }
                    egui::Shape::Text(t) if t.fallback_color == TOKENS.brass_sight => {
                        label = Some(t);
                    }
                    _ => {}
                }
            }
            let plot = plot.expect("polar frame");
            assert_eq!(plot.width(), width);
            let x = plot.left() + (km / 30.0) as f32 * plot.width();
            assert_eq!(
                line.expect("brass pin"),
                [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())]
            );
            let label = label.expect("brass pin label");
            assert_eq!(label.galley.text(), format!("{km:.1} km"));
            let bounds = Rect::from_min_size(label.pos, label.galley.size());
            if width == 24.0 {
                assert!(bounds.width() + 8.0 > width);
                assert_eq!(bounds.left(), plot.left() + 4.0);
            } else {
                assert!(bounds.left() >= plot.left() + 4.0);
                assert!(bounds.right() <= plot.right() - 4.0);
                let ink = label.visual_bounding_rect();
                assert!(ink.left() >= plot.left() + 4.0);
                assert!(ink.right() <= plot.right() - 4.0);
                if km == 15.0 {
                    assert_eq!(bounds.center().x, x);
                }
            }
        }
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
