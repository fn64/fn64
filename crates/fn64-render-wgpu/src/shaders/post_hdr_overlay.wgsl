// Presentation-only linear-light HDR overlay compositor.
//
// Composites an `Rgba8UnormSrgb` UI overlay texture (hardware-decoded to
// premultiplied linear BT.709 RGB + alpha) over an `Rgba16Float` linear BT.709
// HDR game scene texture, then applies the negotiated HDR/SDR output transfer.
//
// Keeping UI composition in linear light avoids egui's non-sRGB gamma
// fallback on `Rgba16Float` / `Rgb10a2Unorm` swapchains, anchors UI diffuse
// white at SDR reference 1.0 (never boosted by HDR highlight lift and never
// clipped to 10,000 nits on BT.2100 PQ), and blends translucent UI panels over
// game pixels in the same linear domain.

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

struct HdrOverlayParams {
    // 0 = SdrSrgb, 1 = HdrScRgbLinear, 2 = HdrExtendedSrgb, 3 = HdrBt2100Pq
    output_encoding: u32,
    // Reference SDR white in nits for PQ (ITU-R BT.2408 default = 203.0).
    hdr_sdr_white_nits: f32,
    _pad0: u32,
    _pad1: u32,
}

@group(0) @binding(0) var game_scene: texture_2d<f32>;
@group(0) @binding(1) var ui_overlay: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: HdrOverlayParams;

const ENC_HDR_SCRGB_LINEAR: u32 = 1u;
const ENC_HDR_EXTENDED_SRGB: u32 = 2u;
const ENC_HDR_BT2100_PQ: u32 = 3u;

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

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(game_scene));
    let coord = clamp(vec2<i32>(floor(input.position.xy)), vec2<i32>(0), size - vec2<i32>(1));
    let game = max(textureLoad(game_scene, coord, 0).rgb, vec3<f32>(0.0));
    let ui = textureLoad(ui_overlay, coord, 0);
    // `ui_overlay` is premultiplied linear RGB + alpha (from egui's
    // `fs_main_linear_framebuffer` into an `Rgba8UnormSrgb` target).
    let composed = max(ui.rgb + game * (1.0 - clamp(ui.a, 0.0, 1.0)), vec3<f32>(0.0));

    switch params.output_encoding {
        case ENC_HDR_SCRGB_LINEAR: {
            return vec4<f32>(composed, 1.0);
        }
        case ENC_HDR_EXTENDED_SRGB: {
            return vec4<f32>(
                srgb_oetf_channel(composed.r),
                srgb_oetf_channel(composed.g),
                srgb_oetf_channel(composed.b),
                1.0,
            );
        }
        case ENC_HDR_BT2100_PQ: {
            let bt2020 = max(bt709_to_bt2020(composed), vec3<f32>(0.0));
            let nits_norm = bt2020 * (params.hdr_sdr_white_nits / 10000.0);
            return vec4<f32>(pq_oetf(nits_norm), 1.0);
        }
        default: {
            return vec4<f32>(clamp(composed, vec3<f32>(0.0), vec3<f32>(1.0)), 1.0);
        }
    }
}
