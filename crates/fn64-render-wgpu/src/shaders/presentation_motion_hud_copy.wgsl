// Presentation-only 120 Hz protected opaque HUD overlay composite pass.
//
// Reads the geometry-resolution current HUD coverage mask (rendered from
// current opaque HUD suffix operations with exact quarter-pixel scissors),
// evaluates the exact Direct VI resampling taps (`axis_x`/`axis_y`), and
// copies bit-exact RGBA8 bytes from the unmodified current HD endpoint under
// any covered tap while keeping the clean interpolated 3D scene outside it.
// Runs after Direct compose and before shared post-processing.

struct HudCopyParams {
    native_width: u32,
    native_height: u32,
    scale: u32,
    // Bits 1..12 and 12..23 match ComposeParams visible columns.
    output_flags: u32,
}

@group(0) @binding(0) var<uniform> params: HudCopyParams;
@group(0) @binding(1) var<storage, read> axis_x: array<u32>;
@group(0) @binding(2) var<storage, read> axis_y: array<u32>;
@group(0) @binding(3) var hud_mask_geom: texture_2d<f32>;
@group(0) @binding(4) var curr_endpoint: texture_2d<f32>;
@group(0) @binding(5) var scene_3d: texture_2d<f32>;
@group(0) @binding(6) var output_tex: texture_storage_2d<rgba8unorm, write>;

const NATIVE_TAP: u32 = 0xffffffffu;
const ONE: u32 = 2048u;

fn mask_hit(x: u32, y: u32) -> bool {
    return textureLoad(hud_mask_geom, vec2<u32>(x, y), 0).r > 0.0;
}

@compute @workgroup_size(8, 8)
fn copy_protected_hud(@builtin(global_invocation_id) id: vec3<u32>) {
    let s = params.scale;
    let x = id.x;
    let y = id.y;
    if x >= params.native_width * s || y >= params.native_height * s {
        return;
    }
    let coord = vec2<u32>(x, y);
    let wx = axis_x[2u * x + 1u];
    let wy = axis_y[2u * y + 1u];
    if wx == NATIVE_TAP || wy == NATIVE_TAP {
        textureStore(output_tex, coord, textureLoad(curr_endpoint, coord, 0));
        return;
    }
    let tx = axis_x[2u * x];
    let ty = axis_y[2u * y];
    let x0 = tx & 0xffffu;
    let x1 = tx >> 16u;
    let y0 = ty & 0xffffu;
    let y1 = ty >> 16u;

    // Cover any output texel touched by a nonzero Direct resampling tap of the
    // current opaque HUD suffix, including edge samples and exact scissors.
    let covered = ((ONE - wx) > 0u && (ONE - wy) > 0u && mask_hit(x0, y0))
        || (wx > 0u && (ONE - wy) > 0u && mask_hit(x1, y0))
        || ((ONE - wx) > 0u && wy > 0u && mask_hit(x0, y1))
        || (wx > 0u && wy > 0u && mask_hit(x1, y1));

    if covered {
        textureStore(output_tex, coord, textureLoad(curr_endpoint, coord, 0));
    } else {
        textureStore(output_tex, coord, textureLoad(scene_3d, coord, 0));
    }
}
