// Presentation-only remaster lighting bloom stages (bright-pass extraction and
// separable 9-tap Gaussian horizontal/vertical blur).
//
// Operates strictly in linear light on `Rgba16Float` host presentation targets
// downstream of guest RDRAM and VI scanout. All taps use clamped `textureLoad`
// with non-negative normalized weights so outputs are strictly finite (zero
// NaN/Inf) across both SDR and HDR pipelines.

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var position: vec2<f32>;
    switch index {
        case 0u: { position = vec2<f32>(-1.0, -1.0); }
        case 1u: { position = vec2<f32>( 3.0, -1.0); }
        default: { position = vec2<f32>(-1.0,  3.0); }
    }
    var output: VertexOutput;
    output.position = vec4<f32>(position, 0.0, 1.0);
    output.uv = position * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    return output;
}

@group(0) @binding(0) var input_tex: texture_2d<f32>;

// High luminance threshold (> 0.82) with smooth quadratic soft knee so
// highlights above 0.82 (skies, suns, torches, lava, speculars, and bright
// white HUD elements) receive gentle soft bloom while darks and midtones stay
// untouched.
const BLOOM_THRESHOLD: f32 = 0.82;
const BLOOM_KNEE: f32 = 0.12;

// Normalized 9-tap Gaussian weights (sigma = 2.0, sum = 1.0).
const GAUSS_W0: f32 = 0.204166;
const GAUSS_W1: f32 = 0.180175;
const GAUSS_W2: f32 = 0.123826;
const GAUSS_W3: f32 = 0.066292;
const GAUSS_W4: f32 = 0.027624;

fn load_clamped(coord: vec2<i32>, max_c: vec2<i32>) -> vec3<f32> {
    let rgb = textureLoad(input_tex, clamp(coord, vec2<i32>(0), max_c), 0).rgb;
    return max(rgb, vec3<f32>(0.0));
}

fn extract_highlight(rgb: vec3<f32>) -> vec3<f32> {
    let c = max(rgb, vec3<f32>(0.0));
    let lum = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    let peak = max(c.r, max(c.g, c.b));
    let brightness = mix(lum, peak, 0.35);
    let soft = clamp(brightness - (BLOOM_THRESHOLD - BLOOM_KNEE), 0.0, 2.0 * BLOOM_KNEE);
    let soft_contrib = (soft * soft) / (4.0 * BLOOM_KNEE);
    let excess = max(soft_contrib, brightness - BLOOM_THRESHOLD);
    if excess <= 0.0 || brightness <= 1.0e-4 {
        return vec3<f32>(0.0);
    }
    return c * (excess / brightness);
}

@fragment
fn fs_bloom_extract(input: VertexOutput) -> @location(0) vec4<f32> {
    let src_size = vec2<i32>(textureDimensions(input_tex));
    let max_c = src_size - vec2<i32>(1);
    let center = input.uv * vec2<f32>(src_size);

    let c00 = extract_highlight(load_clamped(vec2<i32>(floor(center + vec2<f32>(-0.5, -0.5))), max_c));
    let c10 = extract_highlight(load_clamped(vec2<i32>(floor(center + vec2<f32>( 0.5, -0.5))), max_c));
    let c01 = extract_highlight(load_clamped(vec2<i32>(floor(center + vec2<f32>(-0.5,  0.5))), max_c));
    let c11 = extract_highlight(load_clamped(vec2<i32>(floor(center + vec2<f32>( 0.5,  0.5))), max_c));

    let avg = 0.25 * (c00 + c10 + c01 + c11);
    return vec4<f32>(max(avg, vec3<f32>(0.0)), 1.0);
}

fn blur_separable(p: vec2<i32>, axis: vec2<i32>) -> vec4<f32> {
    let max_c = vec2<i32>(textureDimensions(input_tex)) - vec2<i32>(1);
    var acc = load_clamped(p, max_c) * GAUSS_W0;
    acc += (load_clamped(p - axis, max_c) + load_clamped(p + axis, max_c)) * GAUSS_W1;
    acc += (load_clamped(p - axis * 2, max_c) + load_clamped(p + axis * 2, max_c)) * GAUSS_W2;
    acc += (load_clamped(p - axis * 3, max_c) + load_clamped(p + axis * 3, max_c)) * GAUSS_W3;
    acc += (load_clamped(p - axis * 4, max_c) + load_clamped(p + axis * 4, max_c)) * GAUSS_W4;
    return vec4<f32>(max(acc, vec3<f32>(0.0)), 1.0);
}

@fragment
fn fs_bloom_blur_h(input: VertexOutput) -> @location(0) vec4<f32> {
    let p = vec2<i32>(floor(input.position.xy));
    return blur_separable(p, vec2<i32>(1, 0));
}

@fragment
fn fs_bloom_blur_v(input: VertexOutput) -> @location(0) vec4<f32> {
    let p = vec2<i32>(floor(input.position.xy));
    return blur_separable(p, vec2<i32>(0, 1));
}
