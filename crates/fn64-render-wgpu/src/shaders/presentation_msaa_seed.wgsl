// Replicate a presentation span's single-sample seed into every sample of its
// multisampled color attachment. The fragment runs once per pixel and writes
// all covered samples, so a later resolve returns the seed bytes exactly.

@group(0) @binding(0) var seed: texture_2d<f32>;

@vertex
fn seed_vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn seed_fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(seed, vec2<u32>(position.xy), 0);
}
