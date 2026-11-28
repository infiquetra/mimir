// Polar damage application envelope (#640).
//
// Evaluates the exact formulas in src/fitting/polar_envelope.rs
// per pixel. Parity map:
//   turret_chance_to_hit   <-> turret_chance_to_hit
//   expected_hit_multiplier <-> expected_hit_multiplier
//   missile_application    <-> missile_application
// Denominators are clamped away from zero on both sides so no
// NaN/Inf pixel can differ between Metal and Lavapipe.
//
// Gamma rule (#640 repair, carried forward for every later
// wgpu canvas such as the star map): egui-wgpu PREFERS a
// non-sRGB framebuffer (Rgba8Unorm/Bgra8Unorm via
// preferred_framebuffer_format) and draws its own meshes with
// fs_main_gamma_framebuffer, i.e. gamma-encoded bytes written
// verbatim. A custom CallbackTrait shader therefore does NOT
// get a free linear->sRGB encode on those targets: writing
// linear values renders them dark and off-token. Colors here
// arrive as linear uniforms from DesignTokens, are mixed in
// linear space exactly like the CPU fallback, and fs_main
// applies gamma_from_linear_rgb (the exact sRGB curve egui's
// own egui.wgsl uses) UNLESS target_is_srgb says the render
// target format encodes on write itself. The flag is derived
// per frame from the actual RenderState target format.

struct PolarUniforms {
    // 0 = turret, 1 = missile.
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
    color_low: vec4<f32>,
    color_mid: vec4<f32>,
    color_high: vec4<f32>,
    contour_color: vec4<f32>,
    // 1 when the render target format is sRGB (hardware
    // encodes on write); 0 for Unorm gamma framebuffers.
    target_is_srgb: u32,
    pad0: u32,
    pad1: u32,
    pad2: u32,
}

@group(0) @binding(0) var<uniform> u: PolarUniforms;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOut {
    // Fullscreen triangle; egui_wgpu sets the viewport to the
    // paint-callback rect, so uv spans exactly the canvas.
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = positions[vertex_index];
    var out: VertexOut;
    out.position = vec4<f32>(xy, 0.0, 1.0);
    out.uv = xy * 0.5 + vec2<f32>(0.5, 0.5);
    return out;
}

fn sane(x: f32) -> f32 {
    if (x > 0.0 && x < 3.4028235e38) {
        return x;
    }
    return 0.0;
}

// 0-1 sRGB gamma from 0-1 linear: the exact curve in
// egui-wgpu's egui.wgsl (gamma_from_linear_rgb), so a
// gamma-framebuffer write here matches egui's own meshes
// and the CPU fallback's Color32 bytes.
fn gamma_from_linear_rgb(rgb: vec3<f32>) -> vec3<f32> {
    let cutoff = rgb < vec3<f32>(0.0031308);
    let lower = rgb * vec3<f32>(12.92);
    let higher = vec3<f32>(1.055) * pow(rgb, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(higher, lower, cutoff);
}

fn turret_chance_to_hit(distance_m: f32, angular_rad_s: f32) -> f32 {
    let denom = sane(u.tracking) * sane(u.target_sig_radius_m);
    var tracking_term = 0.0;
    if (denom > 0.0) {
        let ratio = (sane(angular_rad_s) * sane(u.signature_resolution)) / denom;
        tracking_term = ratio * ratio;
    } else if (sane(angular_rad_s) > 0.0) {
        tracking_term = 1e30;
    }
    let over_optimal = max(sane(distance_m) - sane(u.optimal_m), 0.0);
    var range_term = 0.0;
    if (sane(u.falloff_m) > 0.0) {
        let ratio = over_optimal / u.falloff_m;
        range_term = ratio * ratio;
    } else if (over_optimal > 0.0) {
        range_term = 1e30;
    }
    return clamp(exp2(-(tracking_term + range_term)), 0.0, 1.0);
}

fn expected_hit_multiplier(chance: f32) -> f32 {
    let c = clamp(chance, 0.0, 1.0);
    if (c <= 0.0) {
        return 0.0;
    }
    if (c < 0.01) {
        return 3.0 * c;
    }
    return 0.03 + (c * c - 0.0001) / 2.0 + 0.49 * (c - 0.01);
}

fn missile_application(target_velocity_ms: f32) -> f32 {
    let sig = sane(u.target_sig_radius_m);
    let radius = sane(u.explosion_radius_m);
    if (radius <= 0.0 || sig <= 0.0) {
        return 0.0;
    }
    let sig_term = sig / radius;
    let velocity_ratio = (sane(u.explosion_velocity_ms) * sig)
        / (radius * max(sane(target_velocity_ms), 1e-3));
    let velocity_term = pow(velocity_ratio, sane(u.damage_reduction_factor));
    return clamp(min(1.0, min(sig_term, velocity_term)), 0.0, 1.0);
}

fn heat_color(value: f32) -> vec4<f32> {
    let t = clamp(value, 0.0, 1.0);
    var color = u.color_low;
    if (t < 0.5) {
        color = mix(u.color_low, u.color_mid, t * 2.0);
    } else {
        color = mix(u.color_mid, u.color_high, (t - 0.5) * 2.0);
    }
    // 25/50/75/90% isolines via screen-space derivatives.
    let width = max(fwidth(value), 1e-6);
    var line = 0.0;
    for (var i = 0; i < 4; i++) {
        var levels = array<f32, 4>(0.25, 0.5, 0.75, 0.9);
        let d = abs(value - levels[i]) / width;
        line = max(line, 1.0 - clamp(d, 0.0, 1.0));
    }
    return mix(color, u.contour_color, line * 0.6);
}

@fragment
fn fs_main(input: VertexOut) -> @location(0) vec4<f32> {
    // uv.y = 1 at the top of the rect (NDC up); transversal
    // grows upward like the CPU grid's row index.
    let distance_m = input.uv.x * max(u.axis_max_range_m, 1.0);
    let transversal_ms = input.uv.y * max(u.axis_max_transversal_ms, 1e-3);
    var application = 0.0;
    if (u.mode == 0u) {
        let angular = transversal_ms / max(distance_m, 1.0);
        application = expected_hit_multiplier(turret_chance_to_hit(distance_m, angular));
    } else {
        if (distance_m <= u.missile_max_range_m) {
            application = missile_application(transversal_ms);
        }
    }
    let linear = heat_color(application);
    // Gamma framebuffer (Unorm): encode like egui's meshes.
    // sRGB framebuffer: the hardware encodes on write.
    if (u.target_is_srgb == 1u) {
        return linear;
    }
    return vec4<f32>(gamma_from_linear_rgb(linear.rgb), linear.a);
}
