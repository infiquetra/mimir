//! Instanced `wgpu` star-map canvas (#645): one draw of
//! camera-facing star billboards, one instanced
//! stargate line pass, and additive jump-range spheres
//! through `egui_wgpu::CallbackTrait`, with a CPU
//! `Painter` fallback when no `RenderState` exists
//! (headless `egui_kittest`, no adapter).
//!
//! Instance preparation is pure CPU work in the
//! `build_*_instances` functions (budget-tested in
//! `starmap::render_prep`: 8,000 stars + 14,000 gates
//! under 1.5 ms best-of-N). Colors always resolve
//! through [`TOKENS`]; the only float color conversion
//! is the sRGB -> linear step the GPU target needs.

use std::sync::Arc;

use eframe::egui_wgpu::wgpu;
use eframe::egui_wgpu::{self, CallbackResources, CallbackTrait};
use egui::epaint::PaintCallbackInfo;
use glam::{Vec2, Vec3};

use super::GpuFormats;
use crate::starmap::graph::{HeatmapMode, UniverseGraph};
use crate::starmap::picking::{project_to_screen, Camera3d, StarPicker};
use crate::ui::tokens::TOKENS;

/// The star-map shader (validated by `naga` in tests).
pub const STAR_MAP_WGSL: &str = include_str!("../shaders/star_map.wgsl");

/// Depth format the live shell requests (`depth_buffer
/// = 32` in `main.rs`, mapped by eframe through
/// `egui_wgpu::depth_format_from_bits(32, 0)`). Pipelines
/// are built for the frame's *actual* depth format
/// ([`GpuFormats::depth`]): `Some(DEPTH_FORMAT)` live,
/// `None` in headless kittest — both must validate
/// (#645 repair, P0-1).
pub const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Depth-stencil state matching the egui pass for one
/// pipeline role: stars/gates write depth and test
/// less-equal; translucent spheres test less-equal
/// without writing. `None` depth format = no state.
fn depth_state(
    depth_format: Option<wgpu::TextureFormat>,
    write_enabled: bool,
) -> Option<wgpu::DepthStencilState> {
    depth_format.map(|format| wgpu::DepthStencilState {
        format,
        depth_write_enabled: Some(write_enabled),
        depth_compare: Some(wgpu::CompareFunction::LessEqual),
        stencil: wgpu::StencilState::default(),
        bias: wgpu::DepthBiasState::default(),
    })
}

// ---------------------------------------------------------------------
// Instance layouts (must match star_map.wgsl locations).
// ---------------------------------------------------------------------

/// Per-star instance: galactic position (ly), billboard
/// size (points), linear RGBA, selection flag, and the
/// decayed intel threat (`0.0..=1.0`, #647) driving the
/// shader pulse ring (zero for quiet systems).
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct StarInstance {
    pub position: [f32; 3],
    pub size_px: f32,
    pub color: [f32; 4],
    pub flags: f32,
    pub threat: f32,
    pub _pad: [f32; 2],
}

impl StarInstance {
    pub fn selected(&self) -> bool {
        self.flags > 0.5
    }
}

/// Per-gate (or route-leg) line instance.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GateInstance {
    pub start: [f32; 3],
    pub _pad0: f32,
    pub end: [f32; 3],
    pub _pad1: f32,
    pub color: [f32; 4],
}

/// Per-sphere instance: center + radius (ly), linear RGBA.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SphereInstance {
    pub center_radius: [f32; 4],
    pub color: [f32; 4],
}

/// Shared uniform block (96 bytes; matches WGSL).
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct StarMapUniforms {
    pub view_proj: [[f32; 4]; 4],
    pub camera_pos: [f32; 4],
    pub viewport_px: [f32; 2],
    pub pixels_per_point: f32,
    pub sphere_alpha: f32,
    /// 1 when the render target encodes sRGB on write;
    /// 0 = gamma framebuffer (Unorm) needing manual encode.
    pub target_is_srgb: u32,
    /// Shader clock in seconds for the
    /// expanding intel pulse rings (#647).
    pub time_secs: f32,
    pub _pad: [u32; 2],
}

/// sRGB token color -> linear RGBA floats for the GPU.
/// Alpha scales by `alpha_scale` (layer opacity tokens).
fn linear_rgba(color: egui::Color32, alpha_scale: f32) -> [f32; 4] {
    fn channel(value: u8) -> f32 {
        let value = f32::from(value) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    [
        channel(color.r()),
        channel(color.g()),
        channel(color.b()),
        (f32::from(color.a()) / 255.0) * alpha_scale.clamp(0.0, 1.0),
    ]
}

/// Security-mode star color for one system.
fn security_color(node: &crate::starmap::graph::SystemNode) -> egui::Color32 {
    if node.is_wormhole_space() {
        TOKENS.sec_wh
    } else if node.security >= 0.45 {
        TOKENS.sec_high
    } else if node.security > 0.0 {
        TOKENS.sec_low
    } else {
        TOKENS.sec_null
    }
}

fn security_size_scale(mode: HeatmapMode, node: &crate::starmap::graph::SystemNode) -> f32 {
    // Keep the dense null-security field readable and let high-security
    // stars stand out without changing the meaning of the security colors.
    if mode != HeatmapMode::Security {
        1.0
    } else if node.security >= 0.45 {
        1.22
    } else if node.security <= 0.0 && !node.is_wormhole_space() {
        0.82
    } else {
        1.0
    }
}

/// Continuous Contested Frontlines ramp (#650 repair):
/// uncontested paints muted, then interpolates muted ->
/// warning -> negative by weight in linear space, so
/// distinct weights read as distinct colors and the
/// security palette keeps its own meaning.
pub fn contested_color(weight: f32) -> [f32; 4] {
    let w = weight.clamp(0.0, 1.0);
    let muted = linear_rgba(TOKENS.text_muted, 0.9);
    if w <= 0.0 {
        return muted;
    }
    let warning = linear_rgba(TOKENS.warning, 1.0);
    let negative = linear_rgba(TOKENS.negative, 1.0);
    let (from, to, t) = if w < 0.5 {
        (muted, warning, w * 2.0)
    } else {
        (warning, negative, (w - 0.5) * 2.0)
    };
    [
        from[0] + (to[0] - from[0]) * t,
        from[1] + (to[1] - from[1]) * t,
        from[2] + (to[2] - from[2]) * t,
        1.0,
    ]
}

/// Build star billboard instances. Modes without real
/// data render neutral muted points — never a fabricated
/// heat ramp (the view badges "Awaiting data"). `threats`
/// (#647) maps system id to decayed intel score: hit
/// systems tint toward the danger token, grow by the
/// threat boost, and carry the pulse attribute.
pub fn build_star_instances(
    graph: &UniverseGraph,
    mode: HeatmapMode,
    selected: Option<u32>,
    highlighted: Option<&[u32]>,
    threats: Option<&std::collections::HashMap<i64, f32>>,
) -> Vec<StarInstance> {
    build_star_instances_weighted(graph, mode, selected, highlighted, threats, None)
}

/// Weighted variant carrying BOTH live layers: intel
/// `threats` (#647 pulse attribute/tint/growth, drawn
/// in every heatmap mode) and campaign
/// `contested_weights` (#650, the base fill when the
/// Contested Frontlines heatmap is selected). Either
/// may be absent independently.
pub fn build_star_instances_weighted(
    graph: &UniverseGraph,
    mode: HeatmapMode,
    selected: Option<u32>,
    highlighted: Option<&[u32]>,
    threats: Option<&std::collections::HashMap<i64, f32>>,
    contested_weights: Option<&std::collections::HashMap<i64, f32>>,
) -> Vec<StarInstance> {
    // Palette resolved once (the sRGB power curve is the
    // hot cost per star otherwise).
    let muted = linear_rgba(TOKENS.text_muted, 0.9);
    let brass = linear_rgba(TOKENS.brass_sight, 1.0);
    let danger = linear_rgba(TOKENS.negative, 1.0);
    let sec_high = linear_rgba(TOKENS.sec_high, 0.95);
    let sec_low = linear_rgba(TOKENS.sec_low, 0.95);
    let sec_null = linear_rgba(TOKENS.sec_null, 0.95);
    let sec_wh = linear_rgba(TOKENS.sec_wh, 0.95);
    graph
        .nodes()
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let index = index as u32;
            let is_selected = selected == Some(index);
            let is_highlighted = highlighted.is_some_and(|set| set.contains(&index));
            let threat = threats
                .and_then(|map| map.get(&node.system_id))
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            let base_color = if is_highlighted {
                brass
            } else if mode == HeatmapMode::Contested {
                contested_color(
                    contested_weights
                        .and_then(|weights| weights.get(&node.system_id))
                        .copied()
                        .unwrap_or(0.0),
                )
            } else if mode == HeatmapMode::Security {
                if node.is_wormhole_space() {
                    sec_wh
                } else if node.security >= 0.45 {
                    sec_high
                } else if node.security > 0.0 {
                    sec_low
                } else {
                    sec_null
                }
            } else {
                muted
            };
            // Threat tint: halfway toward danger at full
            // score, so the pulse ring (drawn in this color
            // by the shader) reads coral without a shader
            // color literal.
            let tint = threat * 0.5;
            let color = [
                base_color[0] + (danger[0] - base_color[0]) * tint,
                base_color[1] + (danger[1] - base_color[1]) * tint,
                base_color[2] + (danger[2] - base_color[2]) * tint,
                base_color[3],
            ];
            let size_px = if is_selected {
                TOKENS.starmap_star_size_selected_px
            } else if is_highlighted {
                // Route member midpoint between the two
                // token sizes (both values stay tokens).
                (TOKENS.starmap_star_size_px + TOKENS.starmap_star_size_selected_px) * 0.5
            } else {
                TOKENS.starmap_star_size_px * security_size_scale(mode, node)
            };
            StarInstance {
                position: node.position_ly().to_array(),
                size_px: size_px * (1.0 + threat * TOKENS.starmap_threat_size_boost),
                color,
                flags: if is_selected { 1.0 } else { 0.0 },
                threat,
                _pad: [0.0; 2],
            }
        })
        .collect()
}

/// Build stargate line instances in the hairline tone.
pub fn build_gate_instances(graph: &UniverseGraph) -> Vec<GateInstance> {
    let color = linear_rgba(TOKENS.stroke_hairline, 1.0);
    build_gate_instances_colored(graph, color)
}

fn build_gate_instances_colored(graph: &UniverseGraph, color: [f32; 4]) -> Vec<GateInstance> {
    // Positions converted once per node (meters -> ly is
    // three f64 divisions; per-gate reconversion doubles
    // that for every edge endpoint).
    let positions: Vec<[f32; 3]> = graph
        .nodes()
        .iter()
        .map(|node| node.position_ly().to_array())
        .collect();
    graph
        .gates()
        .iter()
        .filter_map(|&(a, b)| {
            let (start, end) = (*positions.get(a as usize)?, *positions.get(b as usize)?);
            Some(GateInstance {
                start,
                _pad0: 0.0,
                end,
                _pad1: 0.0,
                color,
            })
        })
        .collect()
}

/// Build route-leg line instances in brass from a
/// planned jump chain (node-index legs).
pub fn build_route_instances(graph: &UniverseGraph, legs: &[(u32, u32)]) -> Vec<GateInstance> {
    let color = linear_rgba(TOKENS.brass_sight, 0.95);
    legs.iter()
        .filter_map(|&(a, b)| {
            let (from, to) = (graph.node(a)?, graph.node(b)?);
            Some(GateInstance {
                start: from.position_ly().to_array(),
                _pad0: 0.0,
                end: to.position_ly().to_array(),
                _pad1: 0.0,
                color,
            })
        })
        .collect()
}

/// Build jump-sphere instances from `(center_ly, radius_ly)`.
pub fn build_sphere_instances(spheres: &[(Vec3, f32)]) -> Vec<SphereInstance> {
    let color = linear_rgba(TOKENS.cyan_telemetry, 1.0);
    spheres
        .iter()
        .filter(|(center, radius)| center.is_finite() && radius.is_finite() && *radius > 0.0)
        .map(|(center, radius)| SphereInstance {
            center_radius: [center.x, center.y, center.z, *radius],
            color,
        })
        .collect()
}

/// Unit-sphere triangle positions for the sphere pass
/// (lat/long shell, outward normals are the positions).
fn unit_sphere_vertices(sectors: u32, stacks: u32) -> Vec<[f32; 3]> {
    let mut vertices = Vec::new();
    let point = |stack: u32, sector: u32| -> [f32; 3] {
        let phi = std::f32::consts::PI * (stack as f32) / (stacks as f32);
        let theta = std::f32::consts::TAU * (sector as f32) / (sectors as f32);
        [phi.sin() * theta.cos(), phi.cos(), phi.sin() * theta.sin()]
    };
    for stack in 0..stacks {
        for sector in 0..sectors {
            let a = point(stack, sector);
            let b = point(stack, sector + 1);
            let c = point(stack + 1, sector);
            let d = point(stack + 1, sector + 1);
            vertices.extend_from_slice(&[a, c, b, b, c, d]);
        }
    }
    vertices
}

// ---------------------------------------------------------------------
// GPU resources and the paint callback.
// ---------------------------------------------------------------------

struct StarMapGpu {
    /// Formats these pipelines were baked for; `prepare`
    /// recreates the whole set when either changes.
    formats: GpuFormats,
    star_pipeline: wgpu::RenderPipeline,
    gate_pipeline: wgpu::RenderPipeline,
    sphere_pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    sphere_vertex_buffer: wgpu::Buffer,
    sphere_vertex_count: u32,
    star_buffer: Option<wgpu::Buffer>,
    gate_buffer: Option<wgpu::Buffer>,
    route_buffer: Option<wgpu::Buffer>,
    sphere_buffer: Option<wgpu::Buffer>,
    star_count: u32,
    gate_count: u32,
    route_count: u32,
    sphere_count: u32,
    stamp: u64,
}

fn make_buffer<T: bytemuck::Pod>(device: &wgpu::Device, label: &str, data: &[T]) -> wgpu::Buffer {
    use wgpu::util::DeviceExt;
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(label),
        contents: bytemuck::cast_slice(data),
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
    })
}

impl StarMapGpu {
    fn new(device: &wgpu::Device, formats: GpuFormats) -> Self {
        let target_format = formats.color;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("star_map.wgsl"),
            source: wgpu::ShaderSource::Wgsl(STAR_MAP_WGSL.into()),
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("star_map uniforms"),
            size: std::mem::size_of::<StarMapUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("star_map bind group layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("star_map bind group"),
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("star_map pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        // Depth-tested against the pass depth (#645
        // repair, P0-1/P2-3): when the egui pass carries
        // a depth attachment (live shell, Depth32Float)
        // every pipeline declares the matching state —
        // stars and gates write + less-equal, additive
        // spheres less-equal without writes. With no
        // attachment (kittest) every state is `None`.
        // Declaring either side wrong is a wgpu
        // validation error that aborts the app.
        let color_target = |blend: wgpu::BlendState| -> [Option<wgpu::ColorTargetState>; 1] {
            [Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })]
        };

        let star_buffers = [Some(wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<StarInstance>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: 12,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 3,
                    format: wgpu::VertexFormat::Float32,
                },
                wgpu::VertexAttribute {
                    offset: 36,
                    shader_location: 4,
                    format: wgpu::VertexFormat::Float32,
                },
            ],
        })];
        let star_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("star_map stars"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("star_vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &star_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("star_fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &color_target(wgpu::BlendState::ALPHA_BLENDING),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: depth_state(formats.depth, true),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let gate_buffers = [Some(wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<GateInstance>() as u64,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x4,
                },
            ],
        })];
        let gate_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("star_map gates"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("gate_vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &gate_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("gate_fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &color_target(wgpu::BlendState::ALPHA_BLENDING),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                ..Default::default()
            },
            depth_stencil: depth_state(formats.depth, true),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sphere_vertices = unit_sphere_vertices(28, 18);
        let sphere_vertex_count = sphere_vertices.len() as u32;
        let sphere_vertex_buffer = make_buffer(device, "star_map sphere verts", &sphere_vertices);
        let sphere_buffers = [
            Some(wgpu::VertexBufferLayout {
                array_stride: 12,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &[wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                }],
            }),
            Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<SphereInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &[
                    wgpu::VertexAttribute {
                        offset: 0,
                        shader_location: 1,
                        format: wgpu::VertexFormat::Float32x4,
                    },
                    wgpu::VertexAttribute {
                        offset: 16,
                        shader_location: 2,
                        format: wgpu::VertexFormat::Float32x4,
                    },
                ],
            }),
        ];
        let sphere_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        };
        let sphere_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("star_map spheres"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("sphere_vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &sphere_buffers,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("sphere_fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &color_target(sphere_blend),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                front_face: wgpu::FrontFace::Ccw,
                // Render the far shell (front faces culled)
                // so the bubble reads as a volume.
                cull_mode: Some(wgpu::Face::Front),
                ..Default::default()
            },
            // Additive volume: depth-tested, never writes.
            depth_stencil: depth_state(formats.depth, false),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        tracing::info!(
            "[STARMAP] GPU pipelines created color={:?} depth={:?}",
            formats.color,
            formats.depth
        );
        Self {
            formats,
            star_pipeline,
            gate_pipeline,
            sphere_pipeline,
            bind_group,
            uniform_buffer,
            sphere_vertex_buffer,
            sphere_vertex_count,
            star_buffer: None,
            gate_buffer: None,
            route_buffer: None,
            sphere_buffer: None,
            star_count: 0,
            gate_count: 0,
            route_count: 0,
            sphere_count: 0,
            stamp: u64::MAX,
        }
    }
}

/// One frame of star-map GPU work. Instance vectors ride
/// in `Arc`s so unchanged layers cost no copy; `stamp`
/// changes whenever any layer's contents change.
pub struct StarMapCallback {
    pub formats: GpuFormats,
    pub uniforms: StarMapUniforms,
    pub stars: Arc<Vec<StarInstance>>,
    pub gates: Arc<Vec<GateInstance>>,
    pub route: Arc<Vec<GateInstance>>,
    pub spheres: Arc<Vec<SphereInstance>>,
    pub stamp: u64,
}

impl CallbackTrait for StarMapCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        // Pipelines are keyed by (color, depth): recreate
        // the whole set when either format changes
        // (surface reconfigure, or a harness swapping the
        // pass attachment), never reuse a stale bake.
        let stale = callback_resources
            .get::<StarMapGpu>()
            .is_some_and(|gpu| gpu.formats != self.formats);
        if stale || callback_resources.get::<StarMapGpu>().is_none() {
            if stale {
                tracing::info!(
                    "[STARMAP] GPU formats changed to color={:?} depth={:?}; pipelines recreated",
                    self.formats.color,
                    self.formats.depth
                );
            }
            callback_resources.insert(StarMapGpu::new(device, self.formats));
        }
        let Some(gpu) = callback_resources.get_mut::<StarMapGpu>() else {
            return Vec::new();
        };
        queue.write_buffer(&gpu.uniform_buffer, 0, bytemuck::bytes_of(&self.uniforms));
        if gpu.stamp != self.stamp {
            gpu.star_buffer = Some(make_buffer(device, "star_map stars inst", &self.stars));
            gpu.gate_buffer = Some(make_buffer(device, "star_map gates inst", &self.gates));
            gpu.route_buffer = Some(make_buffer(device, "star_map route inst", &self.route));
            gpu.sphere_buffer = Some(make_buffer(device, "star_map spheres inst", &self.spheres));
            gpu.star_count = self.stars.len() as u32;
            gpu.gate_count = self.gates.len() as u32;
            gpu.route_count = self.route.len() as u32;
            gpu.sphere_count = self.spheres.len() as u32;
            gpu.stamp = self.stamp;
            tracing::debug!(
                "[STARMAP] GPU instances uploaded stars={} gates={} route={} spheres={}",
                gpu.star_count,
                gpu.gate_count,
                gpu.route_count,
                gpu.sphere_count
            );
        }
        Vec::new()
    }

    fn paint(
        &self,
        info: PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    ) {
        let Some(gpu) = callback_resources.get::<StarMapGpu>() else {
            return;
        };
        let viewport = info.viewport_in_pixels();
        let clip = info.clip_rect_in_pixels();
        render_pass.set_viewport(
            viewport.left_px as f32,
            viewport.top_px as f32,
            viewport.width_px as f32,
            viewport.height_px as f32,
            0.0,
            1.0,
        );
        render_pass.set_scissor_rect(
            clip.left_px.max(0) as u32,
            clip.top_px.max(0) as u32,
            clip.width_px.max(0) as u32,
            clip.height_px.max(0) as u32,
        );
        render_pass.set_bind_group(0, &gpu.bind_group, &[]);

        if gpu.gate_count > 0 {
            if let Some(buffer) = &gpu.gate_buffer {
                render_pass.set_pipeline(&gpu.gate_pipeline);
                render_pass.set_vertex_buffer(0, buffer.slice(..));
                render_pass.draw(0..2, 0..gpu.gate_count);
            }
        }
        if gpu.sphere_count > 0 {
            if let Some(buffer) = &gpu.sphere_buffer {
                render_pass.set_pipeline(&gpu.sphere_pipeline);
                render_pass.set_vertex_buffer(0, gpu.sphere_vertex_buffer.slice(..));
                render_pass.set_vertex_buffer(1, buffer.slice(..));
                render_pass.draw(0..gpu.sphere_vertex_count, 0..gpu.sphere_count);
            }
        }
        if gpu.route_count > 0 {
            if let Some(buffer) = &gpu.route_buffer {
                render_pass.set_pipeline(&gpu.gate_pipeline);
                render_pass.set_vertex_buffer(0, buffer.slice(..));
                render_pass.draw(0..2, 0..gpu.route_count);
            }
        }
        if gpu.star_count > 0 {
            if let Some(buffer) = &gpu.star_buffer {
                render_pass.set_pipeline(&gpu.star_pipeline);
                render_pass.set_vertex_buffer(0, buffer.slice(..));
                render_pass.draw(0..6, 0..gpu.star_count);
            }
        }
    }
}

// ---------------------------------------------------------------------
// Canvas widget: interaction, projection, GPU or CPU paint.
// ---------------------------------------------------------------------

/// What one canvas frame produced for the owning view.
#[derive(Debug, Clone, Copy, Default)]
pub struct CanvasOutcome {
    pub hovered: Option<u32>,
    pub clicked: Option<u32>,
    pub double_clicked: Option<u32>,
}

/// Everything the canvas needs for one frame, bundled so
/// the view's call site stays readable.
pub struct StarMapFrame<'a> {
    pub graph: &'a UniverseGraph,
    /// Demo uses the fixture clock. Live rings follow egui's frame time.
    pub fixed_pulse_seconds: Option<f32>,
    pub camera: &'a mut Camera3d,
    pub selected: Option<u32>,
    pub stars: Arc<Vec<StarInstance>>,
    pub gates: Arc<Vec<GateInstance>>,
    pub route: Arc<Vec<GateInstance>>,
    pub spheres: Arc<Vec<SphereInstance>>,
    pub stamp: u64,
    /// `Some` enables the GPU pass with these exact
    /// formats; `None` is the CPU fallback (headless
    /// kittest, no adapter).
    pub gpu_formats: Option<GpuFormats>,
    /// Active heatmap layer, for the CPU fallback's
    /// colors (the GPU path bakes it into instances).
    pub mode: HeatmapMode,
    /// KD-tree picker for hover ray picks; `None` falls
    /// back to screen-space picking only.
    pub picker: Option<&'a StarPicker>,
    /// Node indices of planned route legs for the CPU
    /// fallback's route lines.
    pub route_legs: &'a [(u32, u32)],
    /// Jump spheres (center node, radius ly) for the
    /// CPU fallback's circles.
    pub sphere_nodes: &'a [(u32, f32)],
}

/// Opening and Reset view framing for the workspace. Keep the known-space
/// center and bring the rim closer now that the canvas fills the pane.
pub fn workspace_camera(graph: &UniverseGraph) -> Camera3d {
    let overview = crate::starmap::picking::default_camera(graph);
    let distance = overview.distance_ly * 0.645;
    // The opening orbit puts the nearer edge of the disk below the centroid.
    // Center that projected footprint while keeping the same orbit.
    let (right, up) = overview.basis();
    let target = overview.target - (right * 0.06 + up * 0.15) * distance;
    Camera3d::new(target, distance)
}

/// Render the interactive canvas into `rect`: orbit /
/// pan / zoom input, smoothed camera, hover picking,
/// then the GPU callback or CPU fallback.
pub fn show_star_map(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    frame: StarMapFrame<'_>,
) -> CanvasOutcome {
    let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Group, true, "Star Map canvas"));
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, TOKENS.radius_card, TOKENS.bg_abyss);
    painter.rect_stroke(
        rect,
        TOKENS.radius_card,
        egui::Stroke::new(TOKENS.starmap_border_stroke, TOKENS.stroke_hairline),
        egui::StrokeKind::Inside,
    );

    // --- Input: orbit (primary drag), pan (secondary), zoom (wheel).
    if response.dragged_by(egui::PointerButton::Primary) {
        let delta = response.drag_delta();
        frame.camera.orbit(
            -delta.x * TOKENS.starmap_orbit_sensitivity,
            -delta.y * TOKENS.starmap_orbit_sensitivity,
        );
    }
    if response.dragged_by(egui::PointerButton::Secondary) {
        let delta = response.drag_delta();
        let world_per_point = world_per_point(frame.camera, rect.height());
        frame
            .camera
            .pan(delta.x * world_per_point, delta.y * world_per_point);
    }
    if response.hovered() {
        let scroll = ui
            .ctx()
            .input_mut(|input| std::mem::take(&mut input.smooth_scroll_delta.y));
        if scroll.abs() > 0.01 {
            frame
                .camera
                .zoom_by((-scroll * TOKENS.starmap_zoom_sensitivity).exp());
        }
    }
    let dt = ui.input(|input| input.stable_dt);
    frame.camera.update(dt);
    // Repaint only while something can still change
    // (#645 repair, P3): an active drag, a camera still
    // gliding toward its goals, or a pointer that moved
    // over the canvas this frame (hover pick changed).
    // A resting mouse must not spin the frame loop.
    let pointer_moved =
        response.hovered() && ui.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
    if response.dragged() || frame.camera.is_animating() || pointer_moved {
        ui.ctx().request_repaint();
    } else if frame.fixed_pulse_seconds.is_none()
        && frame.stars.iter().any(|star| star.threat > 0.01)
    {
        // Threat pulses animate on a slow tick (#647):
        // enough for the expanding ring, never a busy loop.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(120));
    }

    // --- Project for hover picking (visible subset).
    let size = Vec2::new(rect.width(), rect.height());
    let view_projection = frame.camera.view_projection(rect.aspect_ratio());
    let mut projected: Vec<(u32, Vec2)> = Vec::new();
    let mut screen_by_node: Vec<Option<egui::Pos2>> = vec![None; frame.graph.nodes().len()];
    for (index, node) in frame.graph.nodes().iter().enumerate() {
        let Some(screen) = project_to_screen(node.position_ly(), view_projection, size) else {
            continue;
        };
        let margin = TOKENS.starmap_cull_margin_px;
        if !(0.0..=1.0).contains(&screen.z)
            || screen.x < -margin
            || screen.y < -margin
            || screen.x > size.x + margin
            || screen.y > size.y + margin
        {
            continue;
        }
        let local = Vec2::new(screen.x, screen.y);
        projected.push((index as u32, local));
        screen_by_node[index] = Some(rect.min + egui::vec2(local.x, local.y));
    }

    let mut outcome = CanvasOutcome::default();
    if let Some(pointer) = response.hover_pos() {
        let cursor = Vec2::new(pointer.x - rect.min.x, pointer.y - rect.min.y);
        // Hover picking (#645 repair, P2-1): the KD-tree
        // ray pick is primary whenever a picker is wired
        // and the chart is unflattened (the ray lives in
        // unflattened galactic space). The winner must
        // still land inside the on-screen pick radius, so
        // far-zoom frames keep exact screen semantics.
        // Screen-space projection is the documented
        // fallback when no picker exists, the 2D chart
        // is flattened, or the ray finds nothing (for
        // example a wormhole cluster outside the K-space
        // pick bounds).
        let ray_hit = frame.picker.and_then(|picker| {
            if frame.camera.flatten > 0.01 {
                return None;
            }
            let tolerance_ly =
                world_per_point(frame.camera, rect.height()) * TOKENS.starmap_pick_radius_px;
            let (eye, direction) = frame.camera.ray_through_screen(cursor, size);
            let hit = picker.ray_pick(eye, direction, tolerance_ly.max(0.01))?;
            let screen_pos = screen_by_node.get(hit as usize).copied().flatten()?;
            let local = Vec2::new(screen_pos.x - rect.min.x, screen_pos.y - rect.min.y);
            ((local - cursor).length() <= TOKENS.starmap_pick_radius_px).then_some(hit)
        });
        outcome.hovered = ray_hit.or_else(|| {
            crate::starmap::picking::pick_screen(&projected, cursor, TOKENS.starmap_pick_radius_px)
        });
    }
    if response.clicked() {
        outcome.clicked = outcome.hovered;
    }
    if response.double_clicked() {
        outcome.double_clicked = outcome.hovered;
    }

    // --- Paint.
    match frame.gpu_formats {
        Some(formats) => {
            let target_format = formats.color;
            let eye = frame.camera.eye();
            let uniforms = StarMapUniforms {
                view_proj: view_projection.to_cols_array_2d(),
                camera_pos: [eye.x, eye.y, eye.z, 1.0],
                viewport_px: [
                    rect.width() * ui.ctx().pixels_per_point(),
                    rect.height() * ui.ctx().pixels_per_point(),
                ],
                pixels_per_point: ui.ctx().pixels_per_point(),
                sphere_alpha: TOKENS.starmap_sphere_alpha,
                target_is_srgb: u32::from(target_format.is_srgb()),
                time_secs: frame
                    .fixed_pulse_seconds
                    .unwrap_or_else(|| ui.input(|input| input.time) as f32),
                _pad: [0; 2],
            };
            let callback = egui_wgpu::Callback::new_paint_callback(
                rect,
                StarMapCallback {
                    formats,
                    uniforms,
                    stars: Arc::clone(&frame.stars),
                    gates: Arc::clone(&frame.gates),
                    route: Arc::clone(&frame.route),
                    spheres: Arc::clone(&frame.spheres),
                    stamp: frame.stamp,
                },
            );
            painter.add(callback);
        }
        None => {
            paint_cpu_fallback(&painter, &frame, &screen_by_node);
        }
    }

    // Hover ring (both paint paths; egui shapes draw in
    // order after the callback within this layer).
    if let Some(hovered) = outcome.hovered {
        if let Some(Some(pos)) = screen_by_node.get(hovered as usize) {
            painter.circle_stroke(
                *pos,
                TOKENS.starmap_star_size_selected_px * 0.5 + TOKENS.starmap_hover_ring_pad,
                egui::Stroke::new(TOKENS.starmap_ring_stroke, TOKENS.brass_sight),
            );
        }
    }
    let origin_rim = paint_range_rims(&painter, rect, &frame, view_projection);
    paint_system_labels(
        &painter,
        rect,
        &frame,
        &screen_by_node,
        outcome.hovered,
        origin_rim,
    );
    outcome
}

fn paint_range_rims(
    painter: &egui::Painter,
    rect: egui::Rect,
    frame: &StarMapFrame<'_>,
    view_projection: glam::Mat4,
) -> Option<egui::Rect> {
    let size = Vec2::new(rect.width(), rect.height());
    let eye = frame
        .camera
        .model_matrix()
        .inverse()
        .transform_point3(frame.camera.eye());
    let mut origin_rim = None;
    for &(index, radius) in frame.sphere_nodes {
        let Some(node) = frame.graph.node(index) else {
            continue;
        };
        // Project the silhouette in model space so its rim tracks the real range
        // through orbit, zoom and flattening, including on the native Metal pass.
        let center = node.position_ly();
        let to_eye = eye - center;
        let distance = to_eye.length();
        if radius <= 0.0 || distance <= radius {
            continue;
        }
        let axis = to_eye / distance;
        let (u, v) = axis.any_orthonormal_pair();
        let ratio = radius / distance;
        let circle_center = center + axis * (radius * ratio);
        let circle_radius = radius * (1.0 - ratio * ratio).sqrt();
        let rim: Option<Vec<_>> = (0..64)
            .map(|step| {
                let (sin, cos) = (std::f32::consts::TAU * step as f32 / 64.0).sin_cos();
                let edge = circle_center + (u * cos - v * sin) * circle_radius;
                project_to_screen(edge, view_projection, size)
                    .filter(|p| (0.0..=1.0).contains(&p.z))
                    .map(|p| rect.min + egui::vec2(p.x, p.y))
            })
            .collect();
        if let Some(rim) = rim {
            let bounds = egui::Rect::from_points(&rim);
            if rect.intersects(bounds) {
                if rect.contains_rect(bounds) && origin_rim.is_none() {
                    origin_rim = Some(bounds);
                }
                let fill = if frame.gpu_formats.is_some() {
                    egui::Color32::TRANSPARENT // Native pass already shades the volume.
                } else {
                    TOKENS
                        .cyan_telemetry
                        .gamma_multiply(TOKENS.starmap_sphere_alpha * 0.3)
                };
                painter.add(egui::Shape::convex_polygon(
                    rim,
                    fill,
                    egui::Stroke::new(TOKENS.starmap_sphere_stroke, TOKENS.cyan_telemetry),
                ));
            }
        }
    }
    origin_rim
}

/// Resolve these landmarks through the current universe so static annotations
/// use the same names and coordinates as search, selection, and jump planning.
const MAP_LANDMARKS: [i64; 8] = [
    30_000_142, // Jita
    30_002_187, // Amarr
    30_005_196, // Ahbazon
    30_002_813, // Tama
    30_002_538, // Vard
    30_002_659, // Dodixie
    30_004_759, // 1DQ1-A
    30_001_269, // H-PA29
];

fn paint_system_labels(
    painter: &egui::Painter,
    rect: egui::Rect,
    frame: &StarMapFrame<'_>,
    screen_by_node: &[Option<egui::Pos2>],
    hovered: Option<u32>,
    origin_rim: Option<egui::Rect>,
) {
    let origin = frame.sphere_nodes.first().map(|&(index, _)| index);
    let mut threats: Vec<(u32, f32)> = frame
        .stars
        .iter()
        .zip(screen_by_node)
        .enumerate()
        .filter_map(|(index, (star, pos))| {
            (star.threat > 0.01 && pos.is_some_and(|pos| rect.contains(pos)))
                .then_some((index as u32, star.threat))
        })
        .collect();
    threats.sort_by(|(_, a), (_, b)| b.total_cmp(a));
    let candidates = [hovered, frame.selected, origin]
        .into_iter()
        .flatten()
        .chain(threats.iter().take(3).map(|&(index, _)| index))
        .chain(
            MAP_LANDMARKS
                .into_iter()
                .filter_map(|id| frame.graph.index_of(id)),
        );
    let padding = TOKENS.starmap_hover_ring_pad;
    let gap = TOKENS.starmap_star_size_selected_px + padding;
    let mut occupied = Vec::with_capacity(MAP_LANDMARKS.len() + 3);
    for index in candidates {
        if occupied.iter().any(|(placed, _)| *placed == index) {
            continue;
        }
        let Some(pos) = screen_by_node.get(index as usize).copied().flatten() else {
            continue;
        };
        if !rect.contains(pos) {
            continue;
        }
        let Some(node) = frame.graph.node(index) else {
            continue;
        };
        let color = if Some(index) == origin || Some(index) == frame.selected {
            TOKENS.brass_sight
        } else if frame
            .stars
            .get(index as usize)
            .is_some_and(|star| star.threat > 0.01)
        {
            TOKENS.negative
        } else {
            TOKENS.text_primary
        };
        let caption = if Some(index) == hovered {
            format!("{} · {:.3}", node.name, node.security)
        } else {
            node.name.clone()
        };
        let galley = painter.layout_no_wrap(caption, TOKENS.typography.small_font(), color);
        let label_size = galley.size() + egui::vec2(4.0 * padding, 2.0 * padding);
        // Keep callouts outside the jump envelope and try fixed lanes on both
        // sides of each star. The nearest free lane wins in a stable order.
        let span = origin_rim
            .filter(|rim| rim.contains(pos))
            .unwrap_or(egui::Rect::from_pos(pos));
        let spacing = TOKENS.spacing_item_x;
        let label = [0, -1, 1, -2, 2, -3, 3]
            .into_iter()
            .flat_map(|row| {
                let y = pos.y - label_size.y * 0.5 + row as f32 * (label_size.y + spacing);
                [
                    egui::pos2(span.right() + gap, y),
                    egui::pos2(span.left() - gap - label_size.x, y),
                ]
            })
            .map(|start| egui::Rect::from_min_size(start, label_size))
            .find(|label| {
                rect.shrink(padding).contains_rect(*label)
                    && occupied.iter().all(|&(_, prior): &(u32, egui::Rect)| {
                        !label.expand(spacing).intersects(prior)
                    })
                    && origin_rim.is_none_or(|rim| !rim.intersects(*label))
            });
        let Some(label) = label else {
            continue;
        };
        let leader = egui::pos2(
            pos.x.clamp(label.left(), label.right()),
            pos.y.clamp(label.top(), label.bottom()),
        );
        let line_start = pos + (leader - pos).normalized() * TOKENS.starmap_star_size_px;
        painter.line_segment(
            [line_start, leader],
            egui::Stroke::new(TOKENS.starmap_border_stroke, color),
        );
        painter.rect_filled(
            label,
            TOKENS.radius_card,
            TOKENS.bg_abyss.gamma_multiply(0.94),
        );
        painter.galley(
            label.min + egui::vec2(2.0 * padding, padding),
            galley,
            color,
        );
        occupied.push((index, label));
    }
}

/// Light-years covered by one egui point at the camera
/// target depth (for pan speed).
fn world_per_point(camera: &Camera3d, viewport_height_points: f32) -> f32 {
    let height = viewport_height_points.max(1.0);
    2.0 * camera.distance_ly * (crate::starmap::picking::CAMERA_FOV_RAD * 0.5).tan() / height
}

/// CPU fallback for headless runs (kittest): visible
/// gate lines, sphere outlines, route legs, then star
/// points for the on-screen subset. The GPU path is the
/// shipped 120 fps renderer; this exists so snapshots
/// and GPU-less machines still show the real map.
fn paint_cpu_fallback(
    painter: &egui::Painter,
    frame: &StarMapFrame<'_>,
    screen_by_node: &[Option<egui::Pos2>],
) {
    // Gates batched into ONE triangle mesh (thin quads):
    // per-segment line shapes tessellate 7k tiny meshes
    // per frame, which dominated headless frame time.
    let gate_color = TOKENS.stroke_hairline;
    let mut gate_mesh = egui::Mesh::default();
    gate_mesh.reserve_triangles(frame.graph.gates().len() * 2);
    gate_mesh.reserve_vertices(frame.graph.gates().len() * 4);
    let gate_half = TOKENS.starmap_gate_stroke * 0.5;
    let mut drawn_gates = 0usize;
    for &(a, b) in frame.graph.gates() {
        let (Some(start), Some(end)) = (
            screen_by_node.get(a as usize).copied().flatten(),
            screen_by_node.get(b as usize).copied().flatten(),
        ) else {
            continue;
        };
        push_line_quad(&mut gate_mesh, start, end, gate_half, gate_color);
        drawn_gates += 1;
        if drawn_gates >= 20_000 {
            break;
        }
    }
    if !gate_mesh.is_empty() {
        painter.add(egui::Shape::mesh(gate_mesh));
    }

    // Route legs in brass over the gate mesh.
    let route_stroke = egui::Stroke::new(TOKENS.starmap_route_stroke, TOKENS.brass_sight);
    for &(a, b) in frame.route_legs {
        let (Some(start), Some(end)) = (
            screen_by_node.get(a as usize).copied().flatten(),
            screen_by_node.get(b as usize).copied().flatten(),
        ) else {
            continue;
        };
        painter.line_segment([start, end], route_stroke);
    }

    // Stars last so points sit over lines, batched into
    // ONE quad mesh (per-star circle tessellation of
    // 8,490 points dominated headless frame time). Colors
    // honor the active layer exactly like the GPU
    // instances (#645 repair, P3): layers without real
    // data paint neutral muted points, never security
    // colors.
    let mut star_mesh = egui::Mesh::default();
    star_mesh.reserve_triangles(frame.graph.nodes().len() * 2);
    star_mesh.reserve_vertices(frame.graph.nodes().len() * 4);
    let mut selected_ring: Option<(egui::Pos2, f32)> = None;
    for (index, node) in frame.graph.nodes().iter().enumerate() {
        let Some(pos) = screen_by_node[index] else {
            continue;
        };
        let is_selected = frame.selected == Some(index as u32);
        let radius = if is_selected {
            TOKENS.starmap_star_size_selected_px * 0.5
        } else {
            TOKENS.starmap_cpu_star_radius * security_size_scale(frame.mode, node)
        };
        let color = if frame.mode == HeatmapMode::Security {
            security_color(node)
        } else {
            TOKENS.text_muted
        };
        push_point_quad(&mut star_mesh, pos, radius, color);
        if is_selected {
            selected_ring = Some((pos, radius));
        }
    }
    if !star_mesh.is_empty() {
        painter.add(egui::Shape::mesh(star_mesh));
    }
    // Intel threat pulse rings (#647 CPU parity with the
    // shader ring): the instance vector is node-aligned
    // by construction, so threat rides the same index.
    if frame.stars.len() == frame.graph.nodes().len() {
        for (index, star) in frame.stars.iter().enumerate() {
            if star.threat <= 0.05 {
                continue;
            }
            let Some(Some(pos)) = screen_by_node.get(index) else {
                continue;
            };
            let radius = TOKENS.starmap_cpu_star_radius
                + TOKENS.starmap_threat_ring_pad
                + star.threat * TOKENS.starmap_threat_ring_pad;
            painter.circle_stroke(
                *pos,
                radius,
                egui::Stroke::new(
                    TOKENS.starmap_threat_stroke,
                    TOKENS.negative.gamma_multiply(0.4 + 0.6 * star.threat),
                ),
            );
        }
    }
    if let Some((pos, radius)) = selected_ring {
        painter.circle_stroke(
            pos,
            radius + TOKENS.starmap_selected_ring_pad,
            egui::Stroke::new(TOKENS.starmap_ring_stroke, TOKENS.brass_sight),
        );
    }
}

/// Append one colored quad (two triangles) to `mesh`.
fn push_quad(mesh: &mut egui::Mesh, corners: [egui::Pos2; 4], color: egui::Color32) {
    let base = mesh.vertices.len() as u32;
    for corner in corners {
        mesh.colored_vertex(corner, color);
    }
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
}

/// Append one star point quad centered on `center`.
fn push_point_quad(mesh: &mut egui::Mesh, center: egui::Pos2, radius: f32, color: egui::Color32) {
    push_quad(
        mesh,
        [
            egui::pos2(center.x - radius, center.y - radius),
            egui::pos2(center.x + radius, center.y - radius),
            egui::pos2(center.x + radius, center.y + radius),
            egui::pos2(center.x - radius, center.y + radius),
        ],
        color,
    );
}

/// Append one gate line as a thin quad.
fn push_line_quad(
    mesh: &mut egui::Mesh,
    start: egui::Pos2,
    end: egui::Pos2,
    half_width: f32,
    color: egui::Color32,
) {
    let delta = end - start;
    let length = delta.length();
    if !length.is_finite() || length <= 0.0 {
        return;
    }
    let normal = egui::vec2(-delta.y, delta.x) / length * half_width;
    push_quad(
        mesh,
        [start + normal, end + normal, end - normal, start - normal],
        color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contested_ramp_is_continuous_and_zero_is_muted() {
        // #650 repair (P2-1): distinct weights must read
        // as distinct colors, and weight zero is muted.
        assert_eq!(contested_color(0.0), linear_rgba(TOKENS.text_muted, 0.9));
        let quarter = contested_color(0.25);
        let half = contested_color(0.5);
        let hot = contested_color(0.9);
        assert_ne!(quarter, half);
        assert_ne!(half, hot);
        assert_ne!(quarter, contested_color(0.0));
        assert_eq!(contested_color(1.0), linear_rgba(TOKENS.negative, 1.0));
        assert_eq!(contested_color(0.5), linear_rgba(TOKENS.warning, 1.0));
    }

    #[test]
    fn live_depth_bits_map_to_depth_format() {
        // The shell derives the live depth format with
        // the same public mapping eframe applies to
        // `NativeOptions` (`depth_buffer: 32`, stencil
        // default 0 in `main.rs`). Pin the mapping so a
        // dependency bump cannot silently desync the
        // pipelines from the pass attachment again.
        assert_eq!(egui_wgpu::depth_format_from_bits(32, 0), Some(DEPTH_FORMAT));
        assert_eq!(egui_wgpu::depth_format_from_bits(0, 0), None);
        // Both pass shapes produce matching states.
        assert!(depth_state(None, true).is_none());
        let live = depth_state(Some(DEPTH_FORMAT), true).expect("live state");
        assert_eq!(live.format, DEPTH_FORMAT);
        assert_eq!(live.depth_write_enabled, Some(true));
        assert_eq!(live.depth_compare, Some(wgpu::CompareFunction::LessEqual));
        let sphere = depth_state(Some(DEPTH_FORMAT), false).expect("sphere state");
        assert_eq!(sphere.depth_write_enabled, Some(false));
    }

    #[test]
    fn instance_and_uniform_layouts_match_wgsl_offsets() {
        // #647: threat rides at offset 36 (location 4) and
        // time_secs at uniform offset 100; sizes must stay
        // byte-identical to the WGSL blocks.
        assert_eq!(std::mem::size_of::<StarInstance>(), 48);
        assert_eq!(std::mem::offset_of!(StarInstance, threat), 36);
        assert_eq!(std::mem::size_of::<StarMapUniforms>(), 112);
        assert_eq!(std::mem::offset_of!(StarMapUniforms, time_secs), 100);
    }
}
