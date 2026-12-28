// Presentation-only CRT scanline, aperture-grille, and studio-monitor shader pass.
//
// Reads a linear-light viewport-resolution intermediate texture and applies:
//   - Mode 1 (Scanlines): luminance-modulated cosine horizontal scanlines plus
//     subtle corner vignette.
//   - Mode 2 (ApertureGrille): Mode 1 plus vertical RGB aperture-grille triad
//     mask at physical output pixel pitch.
//   - Mode 3 (StudioMonitor): 2.4->2.2 CRT gamma with 1.06 linear midtone
//     compensation, unit-average luminance-modulated Gaussian scanlines with
//     low-ratio attenuation, integer-aligned vertical RGB aperture-grille
//     triads (1 px < 1600p, 2 px 1600p..2999p, 3 px >= 3000p), bright-only
//     single-pass phosphor halation, and rectilinear 0.96..1.0 corner
//     uniformity (no geometric warp).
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
    // 1 = Scanlines, 2 = ApertureGrille, 3 = StudioMonitor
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
const LUMA_BT709: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);
const CRT_APERTURE_GRILLE: u32 = 2u;
const CRT_STUDIO_MONITOR: u32 = 3u;

// Calibrated broadcast CRT 2.4 -> sRGB/OLED 2.2 gamma exponent ratio and
// matching midtone brightness compensation.
const STUDIO_CRT_GAMMA_RATIO: f32 = 1.0909091;
const STUDIO_BRIGHTNESS_COMP: f32 = 1.06;
const STUDIO_HALATION_STRENGTH: f32 = 0.075;

const ENC_HDR_SCRGB_LINEAR: u32 = 1u;
const ENC_HDR_EXTENDED_SRGB: u32 = 2u;
const ENC_HDR_BT2100_PQ: u32 = 3u;

fn safe_pow3(rgb: vec3<f32>, exponent: f32) -> vec3<f32> {
    let positive = max(rgb, vec3<f32>(1.0e-7));
    let powered = pow(positive, vec3<f32>(exponent));
    return select(powered, vec3<f32>(0.0), rgb <= vec3<f32>(0.0));
}

// 4-point Gauss-Legendre quadrature of integral_0^1 exp(-alpha * u^2) du.
// Gives the exact spatial mean of the symmetric Gaussian beam over [-1, 1]
// to < 1e-4 across alpha in [0.5, 4.0] so scanlines conserve midtone energy.
fn gaussian_scanline_avg(alpha: f32) -> f32 {
    return 0.1739274226 * exp(-alpha * 0.0048207810)
        + 0.3260725774 * exp(-alpha * 0.1089062557)
        + 0.3260725774 * exp(-alpha * 0.4488872993)
        + 0.1739274226 * exp(-alpha * 0.8659570926);
}

fn bright_extract(rgb: vec3<f32>) -> vec3<f32> {
    let clamped = max(rgb, vec3<f32>(0.0));
    let lum = dot(clamped, LUMA_BT709);
    let weight = smoothstep(0.35, 1.0, lum);
    return clamped * weight;
}

fn load_clamped_rgb(coord: vec2<i32>, max_coord: vec2<i32>) -> vec3<f32> {
    let clamped = clamp(coord, vec2<i32>(0), max_coord);
    return max(textureLoad(intermediate, clamped, 0).rgb, vec3<f32>(0.0));
}

// 7-tap bright-only phosphor halation scaled to scanline pitch.
// `bright_extract` zeroes pixels below 0.35 linear luma so darks and midtones
// receive no halo contribution.
fn sample_studio_halation(coord: vec2<i32>, max_coord: vec2<i32>, pitch_px: f32) -> vec3<f32> {
    let sx1 = max(1, i32(round(pitch_px * 0.75)));
    let sx2 = max(2, i32(round(pitch_px * 1.5)));
    let sy1 = max(1, i32(round(pitch_px * 0.65)));

    let c0 = bright_extract(load_clamped_rgb(coord, max_coord));
    let lx1 = bright_extract(load_clamped_rgb(coord + vec2<i32>(-sx1, 0), max_coord));
    let rx1 = bright_extract(load_clamped_rgb(coord + vec2<i32>(sx1, 0), max_coord));
    let lx2 = bright_extract(load_clamped_rgb(coord + vec2<i32>(-sx2, 0), max_coord));
    let rx2 = bright_extract(load_clamped_rgb(coord + vec2<i32>(sx2, 0), max_coord));
    let uy1 = bright_extract(load_clamped_rgb(coord + vec2<i32>(0, -sy1), max_coord));
    let dy1 = bright_extract(load_clamped_rgb(coord + vec2<i32>(0, sy1), max_coord));

    return c0 * 0.08
        + (lx1 + rx1) * 0.24
        + (lx2 + rx2) * 0.08
        + (uy1 + dy1) * 0.14;
}

// Integer physical pixel width per RGB phosphor stripe so the 3-stripe triad
// scales cleanly across 1080p, 1440p, 4K, and Retina displays without moire.
fn studio_grille_stripe_px(viewport_height: u32) -> u32 {
    if viewport_height >= 3000u {
        return 3u;
    }
    if viewport_height >= 1600u {
        return 2u;
    }
    return 1u;
}

fn apply_studio_monitor_crt(
    coord: vec2<i32>,
    max_coord: vec2<i32>,
    vp: vec2<f32>,
    uv: vec2<f32>,
    sample_rgb: vec3<f32>,
) -> vec3<f32> {
    // 1. Calibrated 2.4 -> 2.2 CRT transfer contrast with balanced gain.
    var rgb = safe_pow3(sample_rgb, STUDIO_CRT_GAMMA_RATIO) * STUDIO_BRIGHTNESS_COMP;

    // 2. Soft luminance-modulated Gaussian scanlines with unit spatial mean.
    //    Brighter pixels widen the electron beam so highlights bloom gently
    //    into inter-line gaps instead of crushing brightness.
    let scanlines = f32(max(params.scanlines, 1u));
    let px_per_line = vp.y / scanlines;
    let scan_strength = smoothstep(1.5, 3.0, px_per_line);
    let phase = fract(uv.y * scanlines);
    let u = (phase - 0.5) * 2.0;
    let lum = clamp(dot(sample_rgb, LUMA_BT709), 0.0, 1.0);
    let alpha = mix(2.6, 0.90, lum);
    let avg = max(gaussian_scanline_avg(alpha), 1.0e-4);
    let beam = exp(-alpha * u * u) / avg;
    let scan_mask = mix(1.0, beam, scan_strength);
    rgb *= scan_mask;

    // 3. Moire-free integer-aligned RGB vertical aperture-grille phosphor triads.
    //    Each channel averages ((1 + 2d) + (1 - d) + (1 - d)) / 3 = 1.0 across
    //    every triad, with gentle highlight softening so whites stay neutral.
    let stripe_px = studio_grille_stripe_px(params.viewport.y);
    let triad = (u32(coord.x) / stripe_px) % 3u;
    let mask_depth = mix(0.12, 0.07, lum);
    let hi = 1.0 + 2.0 * mask_depth;
    let lo = 1.0 - mask_depth;
    var mask = vec3<f32>(lo, lo, hi);
    if triad == 0u {
        mask = vec3<f32>(hi, lo, lo);
    } else if triad == 1u {
        mask = vec3<f32>(lo, hi, lo);
    }
    rgb *= mask;

    // 4. Subtle bright-only phosphor halation across glass faceplate.
    let halation = sample_studio_halation(coord, max_coord, clamp(px_per_line, 1.0, 12.0));
    rgb += halation * STUDIO_HALATION_STRENGTH;

    // 5. Flat studio-monitor screen uniformity (no fishbowl curvature).
    let centered = uv * 2.0 - vec2<f32>(1.0);
    let uniformity = clamp(1.0 - dot(centered, centered) * 0.02, 0.96, 1.0);
    return rgb * uniformity;
}

fn expand_hdr_linear(rgb: vec3<f32>, peak: f32) -> vec3<f32> {
    let clamped = max(rgb, vec3<f32>(0.0));
    if peak <= 1.0 {
        return clamped;
    }
    let lum = dot(clamped, LUMA_BT709);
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
    let max_coord = max(size - vec2<i32>(1), vec2<i32>(0));
    let vp = vec2<f32>(max(params.viewport, vec2<u32>(1u)));
    let coord = clamp(vec2<i32>(floor(input.uv * vp)), vec2<i32>(0), max_coord);
    let sample_color = textureLoad(intermediate, coord, 0);
    var rgb = max(sample_color.rgb, vec3<f32>(0.0));

    if params.crt_mode == CRT_STUDIO_MONITOR {
        rgb = apply_studio_monitor_crt(coord, max_coord, vp, input.uv, rgb);
        return encode_output(vec4<f32>(rgb, sample_color.a));
    }

    // Luminance-modulated horizontal scanline profile.
    // Phase 0.5 is scanline center (brightest); 0.0 / 1.0 are dark gaps.
    let scanlines = f32(max(params.scanlines, 1u));
    let phase = fract(input.uv.y * scanlines);
    let dist = abs(phase - 0.5) * 2.0; // 0 at beam center, 1 at inter-line gap
    let lum = clamp(dot(rgb, LUMA_BT709), 0.0, 1.0);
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
