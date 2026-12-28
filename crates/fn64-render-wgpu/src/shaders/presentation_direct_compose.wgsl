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
    // active in `cpu_overlay_mask`.
    output: u32,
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

fn geometry_at(x: u32, y: u32) -> vec3<u32> {
    return vec3<u32>(round(textureLoad(geometry, vec2<u32>(x, y), 0).xyz * 255.0));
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
    let native_idx = (y / s) * params.width + column;
    let native_word = native_field[native_idx];
    let alpha = native_word >> 24u;
    if column < ((params.output >> 1u) & 0x7ffu) || column >= ((params.output >> 12u) & 0x7ffu) {
        textureStore(composed, vec2<u32>(x, y), vec4<f32>(vec4<u32>(0u, 0u, 0u, alpha)) / 255.0);
        return;
    }
    let wx = axis_x[2u * x + 1u];
    let wy = axis_y[2u * y + 1u];
    if wx == NATIVE_TAP || wy == NATIVE_TAP || ((params.output & HAS_CPU_OVERLAY) != 0u
        && (cpu_overlay_mask[native_idx >> 5u] & (1u << (native_idx & 31u))) != 0u) {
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
