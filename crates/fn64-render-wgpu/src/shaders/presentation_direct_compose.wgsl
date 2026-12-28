// Integer port of `production/presentation_geometry/detail.rs`'s CPU
// `direct_raster`. One invocation owns one output texel: the bilinear blend of
// four geometry texels named by the host's exact VI scanout taps.
//
// `axis_x`/`axis_y` hold two words per output sample: `lo | hi << 16`, then
// the weight of `hi` in 1/2048 steps. A 1:1 VI axis has weight 0 everywhere,
// so it copies texels exactly. Each weight product is at most 2^22 and every
// channel sum at most 255 * 2^22, which `u32` carries exactly.

struct ComposeParams {
    width: u32,
    height: u32,
    scale: u32,
    // Bit 0: VI gamma. Bits 1..12 and 12..23: the native columns outside the
    // VI's horizontal guard bands, half open. Bit 23: partial CPU overlay mask
    // active in `cpu_overlay_mask`. Bit 24: 32-bit color precision mode (float
    // bilinear + smooth gamma + sub-LSB TPDF dither).
    output: u32,
    // Native 4:3 VI field width (equals `width` when `native_pad == 0`).
    native_width: u32,
    // Symmetric horizontal widescreen wing columns per side (0 in Classic 4:3).
    native_pad: u32,
    _pad0: u32,
    _pad1: u32,
}

@group(0) @binding(0) var<uniform> params: ComposeParams;
// Tightly packed native post-VI RGBA8888, one little-endian word per pixel.
@group(0) @binding(1) var<storage, read> native_field: array<u32>;
@group(0) @binding(2) var<storage, read> axis_x: array<u32>;
@group(0) @binding(3) var<storage, read> axis_y: array<u32>;
@group(0) @binding(4) var geometry: texture_2d<f32>;
@group(0) @binding(5) var composed: texture_storage_2d<rgba8unorm, write>;
// 1 bit per native pixel (packed LSB-first per u32): when bit 23 of
// `params.output` is set and a native pixel's bit is 1, preserve the live
// native VI color so partial CPU RDRAM updates (HUD/text) are never stale.
@group(0) @binding(6) var<storage, read> cpu_overlay_mask: array<u32>;

const NATIVE_TAP: u32 = 0xffffffffu;
const ONE: u32 = 2048u;
const HAS_CPU_OVERLAY: u32 = 1u << 23u;
const COLOR_32BIT: u32 = 1u << 24u;

fn geometry_at(x: u32, y: u32) -> vec3<u32> {
    return vec3<u32>(round(textureLoad(geometry, vec2<u32>(x, y), 0).xyz * 255.0));
}

fn geometry_at_f32(x: u32, y: u32) -> vec3<f32> {
    return textureLoad(geometry, vec2<u32>(x, y), 0).xyz;
}

// Deterministic triangular-PDF noise in (-0.5, +0.5) LSB for smooth 8-bit store.
fn compose_tpdf_lsb(pos: vec2<u32>) -> f32 {
    var h0 = pos.x * 0x9e3779b1u ^ pos.y * 0x85ebca77u;
    h0 = (h0 ^ (h0 >> 15u)) * 0xc2b2ae3du;
    var h1 = (pos.x + 17u) * 0x27d4eb2du ^ (pos.y + 31u) * 0x165667b1u;
    h1 = (h1 ^ (h1 >> 15u)) * 0x85ebca77u;
    let u0 = f32((h0 >> 16u) & 0xffffu) / 65536.0;
    let u1 = f32((h1 >> 16u) & 0xffffu) / 65536.0;
    return (u0 - u1) * (0.5 / 255.0);
}

@compute @workgroup_size(8, 8)
fn compose_direct(@builtin(global_invocation_id) id: vec3<u32>) {
    let s = params.scale;
    let x = id.x;
    let y = id.y;
    if x >= params.width * s || y >= params.height * s {
        return;
    }
    let column = x / s;
    let pad = params.native_pad;
    let in_native = column >= pad && column < (pad + params.native_width);
    var alpha = 255u;
    var native_word = 0u;
    var native_idx = 0u;
    if in_native {
        let native_col = column - pad;
        native_idx = (y / s) * params.native_width + native_col;
        native_word = native_field[native_idx];
        alpha = native_word >> 24u;
        if pad == 0u && (native_col < ((params.output >> 1u) & 0x7ffu) || native_col >= ((params.output >> 12u) & 0x7ffu)) {
            textureStore(composed, vec2<u32>(x, y), vec4<f32>(vec4<u32>(0u, 0u, 0u, alpha)) / 255.0);
            return;
        }
    }
    let wx = axis_x[2u * x + 1u];
    let wy = axis_y[2u * y + 1u];
    if in_native && (wx == NATIVE_TAP || wy == NATIVE_TAP || ((params.output & HAS_CPU_OVERLAY) != 0u
        && (cpu_overlay_mask[native_idx >> 5u] & (1u << (native_idx & 31u))) != 0u)) {
        let rgb = vec3<u32>(
            native_word & 0xffu,
            (native_word >> 8u) & 0xffu,
            (native_word >> 16u) & 0xffu,
        );
        textureStore(composed, vec2<u32>(x, y), vec4<f32>(vec4<u32>(rgb, alpha)) / 255.0);
        return;
    }
    let tx = axis_x[2u * x];
    let ty = axis_y[2u * y];
    let x0 = tx & 0xffffu;
    let x1 = tx >> 16u;
    let y0 = ty & 0xffffu;
    let y1 = ty >> 16u;
    if (params.output & COLOR_32BIT) != 0u {
        let g00 = geometry_at_f32(x0, y0);
        let g10 = geometry_at_f32(x1, y0);
        let g01 = geometry_at_f32(x0, y1);
        let g11 = geometry_at_f32(x1, y1);
        let fx = f32(wx) / f32(ONE);
        let fy = f32(wy) / f32(ONE);
        let top = mix(g00, g10, fx);
        let bot = mix(g01, g11, fx);
        var rgb_f = mix(top, bot, fy);
        if (params.output & 1u) != 0u {
            rgb_f = sqrt(clamp(rgb_f, vec3<f32>(0.0), vec3<f32>(1.0)));
        }
        // Apply sub-LSB TPDF dither only when bilinear taps differ or VI gamma
        // remaps the sample, keeping uniform flat regions bit-exact.
        let has_variation = any(g00 != g10) || any(g00 != g01) || any(g00 != g11);
        if (has_variation && (wx != 0u || wy != 0u)) || (params.output & 1u) != 0u {
            rgb_f = clamp(rgb_f + vec3<f32>(compose_tpdf_lsb(vec2<u32>(x, y))), vec3<f32>(0.0), vec3<f32>(1.0));
        }
        textureStore(composed, vec2<u32>(x, y), vec4<f32>(rgb_f, f32(alpha) / 255.0));
        return;
    }
    let sum = geometry_at(x0, y0) * ((ONE - wx) * (ONE - wy))
        + geometry_at(x1, y0) * (wx * (ONE - wy))
        + geometry_at(x0, y1) * ((ONE - wx) * wy)
        + geometry_at(x1, y1) * (wx * wy);
    var rgb = (sum + vec3<u32>(1u << 21u)) >> vec3<u32>(22u);
    if (params.output & 1u) != 0u {
        rgb = vec3<u32>(sqrt(vec3<f32>(rgb * 255u)));
    }
    textureStore(composed, vec2<u32>(x, y), vec4<f32>(vec4<u32>(rgb, alpha)) / 255.0);
}
