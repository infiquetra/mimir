// Full client sampled at normalized full-window coordinates.
@group(0) @binding(0) var preview: texture_2d<f32>;
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}
@vertex fn vs(@builtin(vertex_index) i: u32) -> Vertex {
    let uv = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return Vertex(vec4f(uv * vec2f(2, -2) + vec2f(-1, 1), 0, 1), uv);
}
@fragment fn fs(in: Vertex) -> @location(0) vec4f {
    let pixel = vec2i(in.uv * vec2f(textureDimensions(preview)));
    return vec4f(textureLoad(preview, pixel, 0).rgb, 1);
}
