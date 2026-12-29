// Presentation-only VI de-blur pass at field resolution.
//
// Applies an edge-preserving, locally-clamped horizontal deconvolution
// (reverse 3-tap tent filter) in sRGB-encoded space -- matching the encoded
// RGB domain in which N64 VI horizontal resampling operates. Flat regions and
// already-hard 1-pixel steps sit at their 3-tap neighborhood extrema and pass
// through unchanged (zero halos or ringing), while VI-blurred transitions are
// sharpened symmetrically on both the dark and bright sides.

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

// The final two words of PresentParams pack (left, top) and (right, bottom).
@group(0) @binding(1) var<uniform> present: array<vec4<u32>, 2>;
var<private> region: vec4<i32>;

const DEBLUR_STRENGTH: f32 = 0.75;

fn load(p: vec2<i32>) -> vec4<f32> {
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
    let center = load(p);
    let left = load(p + vec2<i32>(-1, 0));
    let right = load(p + vec2<i32>(1, 0));

    // Exact fast-path for flat and hard-step pixels: avoids sRGB round-trip drift.
    let c_srgb = linear_to_srgb(center.rgb);
    let l_srgb = linear_to_srgb(left.rgb);
    let r_srgb = linear_to_srgb(right.rgb);
    let lo = min(c_srgb, min(l_srgb, r_srgb));
    let hi = max(c_srgb, max(l_srgb, r_srgb));
    let avg = 0.5 * (l_srgb + r_srgb);
    let sharpened_srgb = clamp(c_srgb + DEBLUR_STRENGTH * (c_srgb - avg), lo, hi);
    if all(sharpened_srgb == c_srgb) {
        return center;
    }
    return vec4<f32>(srgb_to_linear(sharpened_srgb), center.a);
}
