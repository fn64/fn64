// Presentation-only optional remaster lighting composite shader.
//
// Reads a linear-light viewport-resolution scene intermediate and the blurred
// half-resolution highlight bloom texture, applying:
//   - Subtle screen-space luminance/edge-aware contact-shadow depth grounding
//     strictly below highlight thresholds, protected in deep shadows/black
//     (zero muddying); bilateral edge attenuation suppresses contact darkening
//     above `delta > 0.56` in sqrt-luma (high-contrast 2D HUD edges) and bounds
//     darkening elsewhere to the `0.82` linear floor.
//   - Tasteful soft additive highlight bloom sampled bilinearly in linear light.
//   - Matching SDR / HDR output transfer encoding (or linear passthrough when
//     followed by `post_crt.wgsl`).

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

struct RemasterParams {
    viewport: vec2<u32>,
    // 0 = SdrSrgb (linear passthrough), 1 = HdrScRgbLinear,
    // 2 = HdrExtendedSrgb, 3 = HdrBt2100Pq
    output_encoding: u32,
    _pad0: u32,
    hdr_peak_scale: f32,
    hdr_sdr_white_nits: f32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var scene_tex: texture_2d<f32>;
@group(0) @binding(1) var bloom_tex: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: RemasterParams;

const ENC_HDR_SCRGB_LINEAR: u32 = 1u;
const ENC_HDR_EXTENDED_SRGB: u32 = 2u;
const ENC_HDR_BT2100_PQ: u32 = 3u;

const CONTACT_SHADOW_STRENGTH: f32 = 0.18;
const BLOOM_STRENGTH: f32 = 0.45;

fn perceptual_luma(rgb: vec3<f32>) -> f32 {
    let c = max(rgb, vec3<f32>(0.0));
    let lin = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    return sqrt(max(lin, 0.0));
}

fn load_scene_luma(coord: vec2<i32>, max_c: vec2<i32>) -> f32 {
    let rgb = textureLoad(scene_tex, clamp(coord, vec2<i32>(0), max_c), 0).rgb;
    return perceptual_luma(rgb);
}

fn contact_tap_occlusion(coord: vec2<i32>, max_c: vec2<i32>, center_luma: f32) -> f32 {
    let n_luma = load_scene_luma(coord, max_c);
    let delta = n_luma - center_luma;
    if delta <= 0.015 {
        return 0.0;
    }
    // Bilateral edge gate: suppress occlusion across stark contrast jumps
    // (such as crisp 2D HUD glyphs over dark backdrops) to avoid dark halos.
    let edge_weight = 1.0 - smoothstep(0.32, 0.56, delta);
    return smoothstep(0.015, 0.28, delta) * edge_weight;
}

fn contact_shadow_multiplier(coord: vec2<i32>, max_c: vec2<i32>, scene_rgb: vec3<f32>) -> f32 {
    let center_luma = perceptual_luma(scene_rgb);
    // Keep pure black / very dark shadow floors unmuddied and strictly exempt
    // bright highlights below the bloom threshold.
    let shadow_fade = smoothstep(0.06, 0.22, center_luma);
    let highlight_fade = 1.0 - smoothstep(0.55, 0.80, center_luma);
    let gate = shadow_fade * highlight_fade;
    if gate <= 1.0e-4 {
        return 1.0;
    }

    let step_px = i32(clamp(floor(f32(max(params.viewport.y, 1u)) / 240.0 + 0.5), 1.0, 4.0));
    let r1 = step_px;
    let r2 = max(step_px * 2, 2);

    var inner = 0.0;
    inner += contact_tap_occlusion(coord + vec2<i32>(-r1, 0), max_c, center_luma);
    inner += contact_tap_occlusion(coord + vec2<i32>( r1, 0), max_c, center_luma);
    inner += contact_tap_occlusion(coord + vec2<i32>(0, -r1), max_c, center_luma);
    inner += contact_tap_occlusion(coord + vec2<i32>(0,  r1), max_c, center_luma);

    var outer = 0.0;
    outer += contact_tap_occlusion(coord + vec2<i32>(-r2, -r2), max_c, center_luma);
    outer += contact_tap_occlusion(coord + vec2<i32>( r2, -r2), max_c, center_luma);
    outer += contact_tap_occlusion(coord + vec2<i32>(-r2,  r2), max_c, center_luma);
    outer += contact_tap_occlusion(coord + vec2<i32>( r2,  r2), max_c, center_luma);

    let occlusion = 0.15 * inner + 0.10 * outer;
    return clamp(1.0 - occlusion * gate * CONTACT_SHADOW_STRENGTH, 0.82, 1.0);
}

fn sample_bloom_bilinear(uv: vec2<f32>) -> vec3<f32> {
    let bsize = vec2<i32>(textureDimensions(bloom_tex));
    let max_c = bsize - vec2<i32>(1);
    let pos = uv * vec2<f32>(bsize) - vec2<f32>(0.5);
    let base = vec2<i32>(floor(pos));
    let frac = clamp(pos - floor(pos), vec2<f32>(0.0), vec2<f32>(1.0));
    let c00 = max(textureLoad(bloom_tex, clamp(base, vec2<i32>(0), max_c), 0).rgb, vec3<f32>(0.0));
    let c10 = max(textureLoad(bloom_tex, clamp(base + vec2<i32>(1, 0), vec2<i32>(0), max_c), 0).rgb, vec3<f32>(0.0));
    let c01 = max(textureLoad(bloom_tex, clamp(base + vec2<i32>(0, 1), vec2<i32>(0), max_c), 0).rgb, vec3<f32>(0.0));
    let c11 = max(textureLoad(bloom_tex, clamp(base + vec2<i32>(1, 1), vec2<i32>(0), max_c), 0).rgb, vec3<f32>(0.0));
    let top = mix(c00, c10, frac.x);
    let bot = mix(c01, c11, frac.x);
    return max(mix(top, bot, frac.y), vec3<f32>(0.0));
}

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
    return vec3<f32>(
        0.6274040 * c.r + 0.3292820 * c.g + 0.0433136 * c.b,
        0.0690970 * c.r + 0.9195400 * c.g + 0.0113612 * c.b,
        0.0163916 * c.r + 0.0880132 * c.g + 0.8955950 * c.b,
    );
}

fn pq_oetf(linear_norm: vec3<f32>) -> vec3<f32> {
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
            return vec4<f32>(max(color.rgb, vec3<f32>(0.0)), color.a);
        }
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(scene_tex));
    let max_c = size - vec2<i32>(1);
    let vp = vec2<f32>(max(params.viewport, vec2<u32>(1u)));
    let coord = clamp(vec2<i32>(floor(input.uv * vp)), vec2<i32>(0), max_c);
    let sample_color = textureLoad(scene_tex, coord, 0);
    let scene_rgb = max(sample_color.rgb, vec3<f32>(0.0));

    let ao = contact_shadow_multiplier(coord, max_c, scene_rgb);
    let bloom = sample_bloom_bilinear(input.uv);
    let lit_rgb = scene_rgb * ao + bloom * BLOOM_STRENGTH;

    return encode_output(vec4<f32>(lit_rgb, sample_color.a));
}
