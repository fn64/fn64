// Presentation-only 32-bit color / sky debanding pass at field resolution.
//
// Smooths N64 5-5-5-1 framebuffer and RGBA16 texture color banding across
// skies, water, fog, and lighting gradients while leaving flat regions, sharp
// edges, and fine 1-pixel HUD strokes untouched. Operates in sRGB-encoded
// space where N64 5-bit quantization steps (8-9 / 255) are uniform, with an
// exact fast-path returning `center` unchanged whenever no gradient band is
// detected (zero sRGB round-trip drift).

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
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
    return output;
}

@group(0) @binding(0) var frame: texture_2d<f32>;

// Calibrated to N64 5-5-5-1 step size (8-9 / 255): admits single-step and
// dithered 5-bit bands while rejecting real geometry/HUD/text edges.
const BAND_THRESHOLD: f32 = 14.0 / 255.0;
const SPAN_THRESHOLD: f32 = 22.0 / 255.0;
const MID_THRESHOLD: f32 = 10.0 / 255.0;
const TAU: f32 = 6.28318530718;

@group(0) @binding(1) var<uniform> present: array<vec4<u32>, 2>;
var<private> region: vec4<i32>;

fn load_linear(p: vec2<i32>) -> vec4<f32> {
    return textureLoad(frame, clamp(p, region.xy, region.zw - 1), 0);
}

fn linear_to_srgb_ch(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if x <= 0.0031308 {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn srgb_to_linear_ch(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if x <= 0.04045 {
        return x / 12.92;
    }
    return pow((x + 0.055) / 1.055, 2.4);
}

fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_ch(rgb.r),
        linear_to_srgb_ch(rgb.g),
        linear_to_srgb_ch(rgb.b),
    );
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_ch(rgb.r),
        srgb_to_linear_ch(rgb.g),
        srgb_to_linear_ch(rgb.b),
    );
}

fn max_ch(v: vec3<f32>) -> f32 {
    return max(max(v.r, v.g), v.b);
}

fn hash_u32(p: vec2<u32>, salt: u32) -> f32 {
    var h = (p.x * 0x9e3779b1u) ^ (p.y * 0x85ebca77u) ^ (salt * 0xc2b2ae3du);
    h = (h ^ (h >> 15u)) * 0x27d4eb2du;
    h = h ^ (h >> 13u);
    return f32(h & 0xffffu) / 65536.0;
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    region = vec4<i32>(0, 0, vec2<i32>(textureDimensions(frame)));
    return filter_field(input);
}

@fragment
fn fs_crop(input: VertexOutput) -> @location(0) vec4<f32> {
    let packed = present[1].zw;
    region = vec4<i32>(vec4<u32>(packed & vec2<u32>(65535u), packed >> vec2<u32>(16u)).xzyw);
    return filter_field(input);
}

fn filter_field(input: VertexOutput) -> vec4<f32> {
    let p = vec2<i32>(floor(input.position.xy));
    let up = vec2<u32>(max(p, vec2<i32>(0)));
    let center = load_linear(p);
    let c_srgb = linear_to_srgb(center.rgb);

    let base_angle = hash_u32(up, 1u) * (TAU * 0.25);
    let radii = array<f32, 3>(3.0, 7.0, 13.0);

    var accum = c_srgb * 0.5;
    var weight = 0.5;
    var accepted = 0u;

    for (var ring = 0u; ring < 3u; ring = ring + 1u) {
        let r = radii[ring];
        let ring_angle = base_angle + f32(ring) * (TAU / 12.0);
        for (var dir = 0u; dir < 4u; dir = dir + 1u) {
            let theta = ring_angle + f32(dir) * (TAU * 0.125);
            let off = vec2<i32>(round(vec2<f32>(cos(theta), sin(theta)) * r));
            if off.x == 0 && off.y == 0 {
                continue;
            }
            let a_srgb = linear_to_srgb(load_linear(p + off).rgb);
            let b_srgb = linear_to_srgb(load_linear(p - off).rgb);
            let avg = 0.5 * (a_srgb + b_srgb);

            let diff_ca = max_ch(abs(c_srgb - a_srgb));
            let diff_cb = max_ch(abs(c_srgb - b_srgb));
            let diff_ab = max_ch(abs(a_srgb - b_srgb));
            let diff_mid = max_ch(abs(c_srgb - avg));

            if diff_ca <= BAND_THRESHOLD
                && diff_cb <= BAND_THRESHOLD
                && diff_ab <= SPAN_THRESHOLD
                && diff_mid <= MID_THRESHOLD
            {
                accum += avg;
                weight += 1.0;
                accepted += 1u;
            }
        }
    }

    if accepted == 0u {
        return center;
    }

    let debanded = accum / weight;
    if max_ch(abs(debanded - c_srgb)) < (0.25 / 255.0) {
        return center;
    }

    // Subtle triangular-PDF sub-LSB dither prevents residual 8-bit rounding bands.
    let tpdf = (hash_u32(up, 2u) - hash_u32(up, 3u)) * (0.5 / 255.0);
    let out_srgb = clamp(debanded + vec3<f32>(tpdf), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(srgb_to_linear(out_srgb), center.a);
}
