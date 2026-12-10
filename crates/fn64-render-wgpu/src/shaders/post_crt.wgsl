// Presentation-only CRT scanline & aperture-grille shader pass.
//
// Reads a linear-light viewport-resolution intermediate texture and applies:
//   - Luminance-modulated horizontal scanline beam profile anchored to the
//     source field's scanline count (brighter pixels bloom wider like a CRT
//     electron beam; unit average gain for unclipped midtones, while SDR
//     highlights clip at 1.0).
//   - Optional vertical RGB aperture-grille phosphor triad mask at physical
//     output pixel pitch (mode == 2; unit average gain per channel across 3
//     columns for unclipped midtones).
//   - Subtle corner vignette (intentionally darkens screen corners slightly).
//   - Matching SDR / HDR output transfer encoding.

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

struct CrtParams {
    viewport: vec2<u32>,
    // Virtual scanline count (source field height capped to CRT range).
    scanlines: u32,
    // 1 = Scanlines, 2 = ApertureGrille
    crt_mode: u32,
    // 0 = SdrSrgb, 1 = HdrScRgbLinear, 2 = HdrExtendedSrgb, 3 = HdrBt2100Pq
    output_encoding: u32,
    hdr_peak_scale: f32,
    hdr_sdr_white_nits: f32,
    _pad: u32,
}

@group(0) @binding(0) var intermediate: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: CrtParams;

const PI: f32 = 3.14159265359;
const CRT_APERTURE_GRILLE: u32 = 2u;

const ENC_HDR_SCRGB_LINEAR: u32 = 1u;
const ENC_HDR_EXTENDED_SRGB: u32 = 2u;
const ENC_HDR_BT2100_PQ: u32 = 3u;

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
            return vec4<f32>(clamp(color.rgb, vec3<f32>(0.0), vec3<f32>(1.0)), color.a);
        }
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(intermediate));
    let vp = vec2<f32>(max(params.viewport, vec2<u32>(1u)));
    let coord = clamp(vec2<i32>(floor(input.uv * vp)), vec2<i32>(0), size - vec2<i32>(1));
    let sample_color = textureLoad(intermediate, coord, 0);
    var rgb = max(sample_color.rgb, vec3<f32>(0.0));

    // Luminance-modulated horizontal scanline profile.
    // Phase 0.5 is scanline center (brightest); 0.0 / 1.0 are dark gaps.
    let scanlines = f32(max(params.scanlines, 1u));
    let phase = fract(input.uv.y * scanlines);
    let dist = abs(phase - 0.5) * 2.0; // 0 at beam center, 1 at inter-line gap
    let lum = clamp(dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
    // Brighter phosphors bloom wider, softening scanline depth slightly.
    // `wave` averages 0.5 over a scanline, so `mix(1 - depth, 1 + depth, wave)`
    // has unit average gain (preserving midtone brightness).
    let depth = mix(0.42, 0.22, lum);
    let wave = 0.5 + 0.5 * cos(dist * PI);
    let scan_mask = mix(1.0 - depth, 1.0 + depth, wave);
    rgb *= scan_mask;

    // Aperture grille: subtle RGB vertical phosphor triad mask at output pixel
    // pitch. Each channel averages (1.20 + 0.90 + 0.90) / 3 = 1.0 across a triad.
    if params.crt_mode == CRT_APERTURE_GRILLE {
        let triad = u32(coord.x) % 3u;
        var mask = vec3<f32>(1.0, 1.0, 1.0);
        if triad == 0u {
            mask = vec3<f32>(1.20, 0.90, 0.90);
        } else if triad == 1u {
            mask = vec3<f32>(0.90, 1.20, 0.90);
        } else {
            mask = vec3<f32>(0.90, 0.90, 1.20);
        }
        rgb *= mask;
    }

    // Gentle CRT tube vignette near corners.
    let centered = input.uv * 2.0 - vec2<f32>(1.0);
    let vignette = clamp(1.0 - dot(centered, centered) * 0.08, 0.84, 1.0);
    rgb *= vignette;

    return encode_output(vec4<f32>(rgb, sample_color.a));
}
