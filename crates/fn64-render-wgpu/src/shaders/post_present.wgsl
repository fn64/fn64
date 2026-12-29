// Viewport resampling and SDR/HDR output transfer pass.
//
// Minified axes use exact analytic box integration (falling back to 16
// stratified taps above 16x minification); magnified axes use nearest (Sharp)
// or bilinear (Smooth) weights in linear light. Output encoding matches the
// negotiated surface color space:
//   0 = SdrSrgb (linear passthrough; hardware *Srgb target encodes)
//   1 = HdrScRgbLinear (scRGB linear BT.709 with gentle highlight expansion)
//   2 = HdrExtendedSrgb (extended sRGB OETF over BT.709)
//   3 = HdrBt2100Pq (BT.709 -> BT.2020 + SMPTE ST 2084 PQ OETF)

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

struct PresentParams {
    viewport: vec2<u32>,
    // 0 = Sharp, 1 = Smooth; only magnified axes read it.
    smooth_filter: u32,
    // 0 = SdrSrgb, 1 = HdrScRgbLinear, 2 = HdrExtendedSrgb, 3 = HdrBt2100Pq
    output_encoding: u32,
    // HDR headroom peak multiplier (>= 1.0; ignored for SdrSrgb).
    hdr_peak_scale: f32,
    // Reference SDR white in nits for PQ (ITU-R BT.2408 default = 203.0).
    hdr_sdr_white_nits: f32,
    bounds: vec2<u32>,
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: PresentParams;

const BOX: u32 = 0u;
const BILINEAR: u32 = 1u;
const NEAREST: u32 = 2u;
const BOX_STRATIFIED: u32 = 3u;
const MAX_BOX_TAPS: i32 = 16;

const ENC_SDR_SRGB: u32 = 0u;
const ENC_HDR_SCRGB_LINEAR: u32 = 1u;
const ENC_HDR_EXTENDED_SRGB: u32 = 2u;
const ENC_HDR_BT2100_PQ: u32 = 3u;

struct Axis {
    kind: u32,
    first: i32,
    count: i32,
    lo: f32,
    hi: f32,
}

fn make_axis(index: f32, source: i32, destination: f32) -> Axis {
    let ratio = f32(source) / destination;
    if ratio > 1.0 {
        let lo = index * ratio;
        let hi = (index + 1.0) * ratio;
        let first = i32(floor(lo));
        let count = i32(ceil(hi)) - first;
        if count <= MAX_BOX_TAPS {
            return Axis(BOX, first, count, lo, hi);
        }
        return Axis(BOX_STRATIFIED, first, MAX_BOX_TAPS, lo, hi);
    }
    let center = (index + 0.5) * ratio;
    if params.smooth_filter == 1u {
        let t = center - 0.5;
        let first = i32(floor(t));
        return Axis(BILINEAR, first, 2, t - floor(t), 0.0);
    }
    return Axis(NEAREST, i32(floor(center)), 1, 0.0, 0.0);
}

fn axis_texel(axis: Axis, k: i32, limit: i32) -> i32 {
    if axis.kind == BOX_STRATIFIED {
        let u = axis.lo + (f32(k) + 0.5) * (axis.hi - axis.lo) / f32(axis.count);
        return clamp(i32(floor(u)), 0, limit - 1);
    }
    return clamp(axis.first + k, 0, limit - 1);
}

fn axis_weight(axis: Axis, k: i32) -> f32 {
    switch axis.kind {
        case 0u: {
            let i = f32(axis.first + k);
            return max(0.0, min(i + 1.0, axis.hi) - max(i, axis.lo)) / (axis.hi - axis.lo);
        }
        case 1u: {
            return select(1.0 - axis.lo, axis.lo, k == 1);
        }
        case 3u: {
            return 1.0 / f32(axis.count);
        }
        default: {
            return 1.0;
        }
    }
}

// Smooth luminance-preserving highlight lift for SDR -> HDR presentation:
// darks and midtones follow SDR reference 1:1 while bright highlights smoothly
// expand into the available HDR headroom without hue shifts.
fn expand_hdr_linear(rgb: vec3<f32>, peak: f32) -> vec3<f32> {
    let clamped = max(rgb, vec3<f32>(0.0));
    if peak <= 1.0 {
        return clamped;
    }
    let lum = dot(clamped, vec3<f32>(0.2126, 0.7152, 0.0722));
    let knee = smoothstep(0.5, 1.0, clamp(lum, 0.0, 1.0));
    let gain = mix(1.0, peak, knee * knee);
    return clamped * gain;
}

fn srgb_oetf_channel(c: f32) -> f32 {
    let x = max(c, 0.0);
    if x <= 0.0031308 {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn bt709_to_bt2020(c: vec3<f32>) -> vec3<f32> {
    // ITU-R BT.2087 linear BT.709 (D65) -> BT.2020 (D65) matrix.
    return vec3<f32>(
        0.6274040 * c.r + 0.3292820 * c.g + 0.0433136 * c.b,
        0.0690970 * c.r + 0.9195400 * c.g + 0.0113612 * c.b,
        0.0163916 * c.r + 0.0880132 * c.g + 0.8955950 * c.b,
    );
}

fn pq_oetf(linear_norm: vec3<f32>) -> vec3<f32> {
    // SMPTE ST 2084 PQ OETF for luminance normalized to 10,000 nits.
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let y = clamp(linear_norm, vec3<f32>(0.0), vec3<f32>(1.0));
    let ym1 = pow(y, vec3<f32>(m1));
    let num = vec3<f32>(c1) + c2 * ym1;
    let den = vec3<f32>(1.0) + c3 * ym1;
    return pow(num / den, vec3<f32>(m2));
}

fn encode_output(color: vec4<f32>) -> vec4<f32> {
    switch params.output_encoding {
        case ENC_HDR_SCRGB_LINEAR: {
            let hdr = expand_hdr_linear(color.rgb, params.hdr_peak_scale);
            return vec4<f32>(hdr, color.a);
        }
        case ENC_HDR_EXTENDED_SRGB: {
            let hdr = expand_hdr_linear(color.rgb, params.hdr_peak_scale);
            return vec4<f32>(
                srgb_oetf_channel(hdr.r),
                srgb_oetf_channel(hdr.g),
                srgb_oetf_channel(hdr.b),
                color.a,
            );
        }
        case ENC_HDR_BT2100_PQ: {
            let hdr = expand_hdr_linear(color.rgb, params.hdr_peak_scale);
            let bt2020 = max(bt709_to_bt2020(hdr), vec3<f32>(0.0));
            let nits_norm = bt2020 * (params.hdr_sdr_white_nits / 10000.0);
            return vec4<f32>(pq_oetf(nits_norm), color.a);
        }
        default: {
            return color;
        }
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    return sample_region(input.uv, vec2<i32>(0), vec2<i32>(textureDimensions(frame)));
}

@fragment
fn fs_crop(input: VertexOutput) -> @location(0) vec4<f32> {
    let packed = params.bounds;
    let bounds = vec4<i32>(vec4<u32>(packed & vec2<u32>(65535u), packed >> vec2<u32>(16u)).xzyw);
    return sample_region(input.uv, bounds.xy, bounds.zw - bounds.xy);
}

fn sample_region(uv: vec2<f32>, origin: vec2<i32>, size: vec2<i32>) -> vec4<f32> {
    let destination = vec2<f32>(max(params.viewport, vec2<u32>(1u)));
    let index = floor(uv * destination);
    let x = make_axis(index.x, size.x, destination.x);
    let y = make_axis(index.y, size.y, destination.y);
    var color = vec4<f32>(0.0);
    for (var j = 0; j < y.count; j++) {
        let wy = axis_weight(y, j);
        let ty = axis_texel(y, j, size.y);
        for (var i = 0; i < x.count; i++) {
            let tx = axis_texel(x, i, size.x);
            color += textureLoad(frame, origin + vec2<i32>(tx, ty), 0) * (axis_weight(x, i) * wy);
        }
    }
    return encode_output(color);
}
