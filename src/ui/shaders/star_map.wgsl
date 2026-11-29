// Star Map (#645): instanced star billboards, stargate
// lines, and translucent jump-range spheres for the
// 2D/3D New Eden map. One shared uniform block; three
// pipelines. All world positions are light-years and
// the view-projection already carries the flatten
// (2D<->3D) model scale from the CPU camera rig.
// Gamma rule (#640 P1-1 carried forward): colors arrive
// linear; fragment exits encode via encode_for_target
// unless the target is sRGB. The egui callback pass has
// NO depth attachment, so pipelines declare no
// depth-stencil state (draw order: spheres, gates, stars).

struct Uniforms {
    view_proj: mat4x4<f32>,
    camera_pos: vec4<f32>,
    viewport_px: vec2<f32>,
    pixels_per_point: f32,
    sphere_alpha: f32,
    // 1 when the target encodes sRGB on write; egui_wgpu
    // prefers non-sRGB Unorm (gamma framebuffer), where
    // fragment exits must encode manually or linear colors
    // render dark and off-token (lesson of #640 P1-1).
    target_is_srgb: u32,
    // Shader clock (seconds) for intel pulse rings (#647).
    time_secs: f32,
};

// Exact sRGB curve from egui-wgpu's egui.wgsl
// (gamma_from_linear_rgb), matching the CPU fallback.
fn gamma_from_linear_rgb(rgb: vec3<f32>) -> vec3<f32> {
    let cutoff = rgb < vec3<f32>(0.0031308);
    let lower = rgb * vec3<f32>(12.92);
    let higher = vec3<f32>(1.055) * pow(rgb, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(higher, lower, cutoff);
}

fn encode_for_target(color: vec4<f32>) -> vec4<f32> {
    if (uniforms.target_is_srgb == 1u) {
        return color;
    }
    return vec4<f32>(gamma_from_linear_rgb(color.rgb), color.a);
}

@group(0) @binding(0) var<uniform> uniforms: Uniforms;

// ---------- Stars: instanced camera-facing quads ----------

struct StarVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) flags: f32,
    @location(3) threat: f32,
};

fn quad_corner(vertex_index: u32) -> vec2<f32> {
    switch (vertex_index % 6u) {
        case 0u: { return vec2<f32>(-1.0, -1.0); }
        case 1u: { return vec2<f32>(1.0, -1.0); }
        case 2u: { return vec2<f32>(1.0, 1.0); }
        case 3u: { return vec2<f32>(-1.0, -1.0); }
        case 4u: { return vec2<f32>(1.0, 1.0); }
        default: { return vec2<f32>(-1.0, 1.0); }
    }
}

@vertex
fn star_vs(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) position: vec3<f32>,
    @location(1) size_px: f32,
    @location(2) color: vec4<f32>,
    @location(3) flags: f32,
    @location(4) threat: f32,
) -> StarVsOut {
    var out: StarVsOut;
    let corner = quad_corner(vertex_index);
    var clip = uniforms.view_proj * vec4<f32>(position, 1.0);
    let device_size = max(size_px, 1.0) * max(uniforms.pixels_per_point, 0.01);
    let ndc_extent = device_size * 2.0 / max(uniforms.viewport_px, vec2<f32>(1.0));
    clip = vec4<f32>(
        clip.x + corner.x * 0.5 * ndc_extent.x * clip.w,
        clip.y + corner.y * 0.5 * ndc_extent.y * clip.w,
        clip.z,
        clip.w,
    );
    out.clip = clip;
    out.uv = corner * 0.5 + 0.5;
    out.color = color;
    out.flags = flags;
    out.threat = threat;
    return out;
}

@fragment
fn star_fs(in: StarVsOut) -> @location(0) vec4<f32> {
    let p = in.uv * 2.0 - 1.0;
    let d = length(p);
    if (d > 1.0) {
        discard;
    }
    let core = smoothstep(0.55, 0.22, d);
    let glow = pow(max(0.0, 1.0 - d), 2.2) * 0.55;
    var rgb = in.color.rgb;
    var alpha = clamp(core + glow, 0.0, 1.0) * in.color.a;
    if (in.threat > 0.01) {
        // Expanding intel pulse ring (#647): radius cycles
        // outward and fades, strength scaled by the decayed
        // threat score. The pulse luminance is added
        // equally to every channel, so it reads as a
        // brightening wash over the CPU-tinted base.
        let cycle = fract(uniforms.time_secs * 0.45);
        let ring_r = 0.25 + cycle * 0.70;
        let pulse = smoothstep(0.09, 0.01, abs(d - ring_r)) * (1.0 - cycle) * in.threat;
        rgb = rgb + pulse * 0.9;
        alpha = max(alpha, pulse);
    }
    if (in.flags > 0.5) {
        // Selection ring at the billboard rim.
        let ring = smoothstep(0.10, 0.02, abs(d - 0.86));
        rgb = mix(rgb, vec3<f32>(1.0), ring * 0.85);
        alpha = max(alpha, ring);
    }
    if (alpha < 0.004) {
        discard;
    }
    return encode_for_target(vec4<f32>(rgb, alpha));
}

// ---------- Stargates / route legs: instanced lines ----------

struct GateVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn gate_vs(
    @builtin(vertex_index) vertex_index: u32,
    @location(0) start: vec3<f32>,
    @location(1) end: vec3<f32>,
    @location(2) color: vec4<f32>,
) -> GateVsOut {
    var out: GateVsOut;
    let point = select(start, end, (vertex_index % 2u) == 1u);
    out.clip = uniforms.view_proj * vec4<f32>(point, 1.0);
    out.color = color;
    return out;
}

@fragment
fn gate_fs(in: GateVsOut) -> @location(0) vec4<f32> {
    return encode_for_target(in.color);
}

// ---------- Jump spheres: instanced unit-sphere shell ----------

struct SphereVsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
};

@vertex
fn sphere_vs(
    @location(0) unit_pos: vec3<f32>,
    @location(1) center_radius: vec4<f32>,
    @location(2) color: vec4<f32>,
) -> SphereVsOut {
    var out: SphereVsOut;
    let world = center_radius.xyz + unit_pos * center_radius.w;
    out.clip = uniforms.view_proj * vec4<f32>(world, 1.0);
    out.world_pos = world;
    out.normal = normalize(unit_pos + vec3<f32>(1e-6));
    out.color = color;
    return out;
}

@fragment
fn sphere_fs(in: SphereVsOut) -> @location(0) vec4<f32> {
    let view_dir = normalize(uniforms.camera_pos.xyz - in.world_pos + vec3<f32>(1e-5));
    let facing = abs(dot(normalize(in.normal), view_dir));
    let fresnel = pow(clamp(1.0 - facing, 0.0, 1.0), 2.0);
    let alpha = uniforms.sphere_alpha * (0.30 + 0.70 * fresnel) * in.color.a;
    return encode_for_target(vec4<f32>(in.color.rgb, alpha));
}
