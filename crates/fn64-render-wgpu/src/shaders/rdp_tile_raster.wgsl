// GPU-resident RDP tile rasterizer compute shaders (`FillRectangle` + `TextureRectangle`).
//
// Operates on device-resident `u32`-packed `color_cov` storage buffers:
// - Rgba16 (`target_pixels` words):
//     bits [0..16) = native RGBA5551 pixel (u16), bits [16..20) = exact 3-bit coverage (1..=8)
// - Rgba32 (`2 * target_pixels` words):
//     `rdp_color_cov[idx]` = big-endian 32-bit R<<24 | G<<16 | B<<8 | A
//     `rdp_color_cov[target_pixels + idx]` = exact 3-bit coverage (1..=8)
//
// Concatenated with `COLOR_COMBINER_WGSL` and `compute_tmem_sample_wgsl()` in `shader_manifest.rs`
// so TMEM addressing/TLUT/filtering and 1-cycle/2-cycle color combining share one single WGSL authority.

const TEXRECT_FLAG_FLIPPED: u32 = 1u << 0u;
const TEXRECT_FLAG_BILERP: u32 = 1u << 1u;
const TEXRECT_FLAG_CYCLE_SHIFT: u32 = 2u;
const TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD: u32 = 1u << 4u;
const TEXRECT_FLAG_ALPHA_CVG_SEL: u32 = 1u << 5u;
const TEXRECT_FLAG_CVG_X_ALPHA: u32 = 1u << 6u;
const TEXRECT_FLAG_CVG_DST_SHIFT: u32 = 7u;
const TEXRECT_FLAG_IMAGE_READ_EN: u32 = 1u << 9u;
const TEXRECT_FLAG_FORCE_BLEND: u32 = 1u << 10u;
const TEXRECT_FLAG_AA_EN: u32 = 1u << 11u;
const TEXRECT_FLAG_COLOR_ON_CVG: u32 = 1u << 12u;

struct RdpFillRectOpUniform {
    target_width: u32,
    target_format: u32, // 0 = Rgba16, 1 = Rgba32
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
    fill_color: u32,
    target_pixels: u32,
}

struct RdpTexRectOpUniform {
    target_width: u32,
    target_format: u32, // 0 = Rgba16, 1 = Rgba32
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
    col_offset: u32,
    row_offset: u32,
    s_start: i32,
    t_start: i32,
    s_delta: i32,
    t_delta: i32,
    s_div: i32,
    t_div: i32,
    flags: u32,
    tmem_state_idx: u32,
    blend_alpha_threshold: u32,
    combine_word0: u32,
    combine_word1: u32,
    prim_lod_frac: f32,
    prim_color: vec4<f32>,
    env_color: vec4<f32>,
    target_pixels: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

struct RdpDispatchIndex {
    op_index: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(1) @binding(0)
var<storage, read_write> rdp_color_cov: array<u32>;
@group(1) @binding(1)
var<storage, read> rdp_fill_ops: array<RdpFillRectOpUniform>;
@group(1) @binding(2)
var<storage, read> rdp_texrect_ops: array<RdpTexRectOpUniform>;
@group(1) @binding(3)
var<storage, read_write> rdp_status: atomic<u32>;
@group(2) @binding(0)
var<uniform> rdp_dispatch: RdpDispatchIndex;

@compute @workgroup_size(8, 8, 1)
fn rdp_fill_rect_u32(@builtin(global_invocation_id) gid: vec3<u32>) {
    let op = rdp_fill_ops[rdp_dispatch.op_index];
    if gid.x >= op.width || gid.y >= op.height {
        return;
    }
    let x = op.x0 + gid.x;
    let y = op.y0 + gid.y;
    let idx = y * op.target_width + x;
    if op.target_format == 0u {
        let halfword = select(op.fill_color & 0xffffu, (op.fill_color >> 16u) & 0xffffu, (x & 1u) == 0u);
        let cov = select(1u, 8u, (halfword & 1u) != 0u);
        rdp_color_cov[idx] = halfword | (cov << 16u);
    } else {
        // Matches `fill.rs::decode_fill_cycle_pixel` + `execute_fill_rectangle` bit-for-bit:
        // written alpha byte is `expand_five(a & 0x1f)`, while exact coverage comes from `a >> 5`.
        let a_raw = op.fill_color & 0xffu;
        let a5 = a_raw & 0x1fu;
        let a_expanded = (a5 << 3u) | (a5 >> 2u);
        rdp_color_cov[idx] = (op.fill_color & 0xffffff00u) | a_expanded;
        let stored_cov = (a_raw >> 5u) & 7u;
        rdp_color_cov[op.target_pixels + idx] = stored_cov + 1u;
    }
}

fn div_euclid_i32(lhs: i32, rhs: i32) -> i32 {
    let q = lhs / rhs;
    let r = lhs % rhs;
    return select(q, q - 1, r < 0);
}

fn wrap_s10_5_i16(v: i32) -> i32 {
    let low16 = v & 0xffff;
    return select(low16, low16 - 65536, (low16 & 0x8000) != 0);
}

fn float_to_u8_rdp(v: f32) -> u32 {
    return u32(clamp(round(v * 255.0), 0.0, 255.0));
}

fn pack_rgba16_from_u8(r: u32, g: u32, b: u32, cov_count: u32) -> u32 {
    let r5 = (r >> 3u) & 0x1fu;
    let g5 = (g >> 3u) & 0x1fu;
    let b5 = (b >> 3u) & 0x1fu;
    let stored_cov = (cov_count - 1u) & 7u;
    let low_bit = (stored_cov >> 2u) & 1u;
    let halfword = (r5 << 11u) | (g5 << 6u) | (b5 << 1u) | low_bit;
    return halfword | (cov_count << 16u);
}

fn pack_rgba32_word(r: u32, g: u32, b: u32, a: u32) -> u32 {
    return ((r & 0xffu) << 24u) | ((g & 0xffu) << 16u) | ((b & 0xffu) << 8u) | (a & 0xffu);
}

@compute @workgroup_size(8, 8, 1)
fn rdp_texrect_u32(@builtin(global_invocation_id) gid: vec3<u32>) {
    let op = rdp_texrect_ops[rdp_dispatch.op_index];
    if gid.x >= op.width || gid.y >= op.height {
        return;
    }
    tmem_state_index = op.tmem_state_idx;

    let src_col = i32(op.col_offset + gid.x);
    let src_row = i32(op.row_offset + gid.y);
    let flipped = (op.flags & TEXRECT_FLAG_FLIPPED) != 0u;
    let s_idx = select(src_col, src_row, flipped);
    let t_idx = select(src_row, src_col, flipped);
    let raw_s = wrap_s10_5_i16(op.s_start + div_euclid_i32(op.s_delta * s_idx, op.s_div));
    let raw_t = wrap_s10_5_i16(op.t_start + div_euclid_i32(op.t_delta * t_idx, op.t_div));

    let filter_bilerp = (op.flags & TEXRECT_FLAG_BILERP) != 0u;
    var sample: TmemSampleResult;
    if filter_bilerp {
        sample = sample_committed_rgba16_three_nearest_bound(raw_s, raw_t);
    } else {
        sample = sample_committed_rgba16_point_bound(raw_s, raw_t);
    }
    if sample.status != TMEM_SAMPLE_STATUS_OK {
        atomicMin(&rdp_status, sample.status);
        return;
    }

    let cycle_mode = (op.flags >> TEXRECT_FLAG_CYCLE_SHIFT) & 3u;
    var color = sample.color;
    if cycle_mode != 0u {
        let params = CombineParams(op.combine_word0, op.combine_word1);
        var inputs: CombinerInputs;
        inputs.tex_val0 = sample.color;
        inputs.tex_val1 = vec4<f32>(0.0);
        inputs.prim_color = op.prim_color;
        inputs.shade_color = vec4<f32>(0.0);
        inputs.env_color = op.env_color;
        inputs.key_center = vec3<f32>(0.0);
        inputs.key_scale = vec3<f32>(0.0);
        inputs.lod_fraction = 0.0;
        inputs.prim_lod_frac = op.prim_lod_frac;
        inputs.noise = 0.0;
        inputs.k4 = 0.0;
        inputs.k5 = 0.0;
        if cycle_mode == 1u {
            color = run_one_cycle(params, inputs).combiner_color;
        } else {
            color = run_two_cycle(params, inputs).combiner_color;
        }
    }

    let r = float_to_u8_rdp(color.r);
    let g = float_to_u8_rdp(color.g);
    let b = float_to_u8_rdp(color.b);
    var a = float_to_u8_rdp(color.a);

    let x = op.x0 + gid.x;
    let y = op.y0 + gid.y;
    let idx = y * op.target_width + x;

    // Copy cycle: alpha compare only, always writes Coverage::FULL and preserves raw alpha on RGBA32.
    if cycle_mode == 0u {
        if (op.flags & TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD) != 0u && a < op.blend_alpha_threshold {
            return;
        }
        if op.target_format == 0u {
            rdp_color_cov[idx] = pack_rgba16_from_u8(r, g, b, 8u);
        } else {
            rdp_color_cov[idx] = pack_rgba32_word(r, g, b, a);
            rdp_color_cov[op.target_pixels + idx] = 8u;
        }
        return;
    }

    let alpha_cvg_sel = (op.flags & TEXRECT_FLAG_ALPHA_CVG_SEL) != 0u;
    let cvg_x_alpha = (op.flags & TEXRECT_FLAG_CVG_X_ALPHA) != 0u;
    var frag_cov = 8u;
    if cvg_x_alpha {
        // Matches `Coverage::times_alpha`: `(count * alpha + 127) / 255`.
        let scaled = (frag_cov * a + 127u) / 255u;
        if scaled == 0u {
            return;
        }
        frag_cov = min(scaled, 8u);
    }
    if alpha_cvg_sel {
        // Matches `Coverage::alpha`: `(count * 255 + 4) / 8`.
        a = (frag_cov * 255u + 4u) / 8u;
    }
    if (op.flags & TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD) != 0u && a < op.blend_alpha_threshold {
        return;
    }

    let existing = rdp_color_cov[idx];
    let dst_cov = select(
        rdp_color_cov[op.target_pixels + idx],
        (existing >> 16u) & 0xfu,
        op.target_format == 0u,
    );
    let image_read_en = (op.flags & TEXRECT_FLAG_IMAGE_READ_EN) != 0u;
    let force_blend = (op.flags & TEXRECT_FLAG_FORCE_BLEND) != 0u;
    let aa_en = (op.flags & TEXRECT_FLAG_AA_EN) != 0u;
    let color_on_cvg = (op.flags & TEXRECT_FLAG_COLOR_ON_CVG) != 0u;
    let cvg_dst = (op.flags >> TEXRECT_FLAG_CVG_DST_SHIFT) & 3u;

    var out_cov = 8u;
    var coverage_carry = false;
    if image_read_en {
        let sum = frag_cov + dst_cov;
        let wraps = sum > 8u;
        let blend_en = force_blend || (aa_en && !wraps);
        coverage_carry = wraps;
        if cvg_dst == 0u {
            // Clamp
            out_cov = select(frag_cov, min(sum, 8u), blend_en);
        } else if cvg_dst == 1u {
            // Wrap
            out_cov = select(sum, sum - 8u, wraps);
        } else if cvg_dst == 2u {
            // Full
            out_cov = 8u;
        } else {
            // Save
            out_cov = dst_cov;
        }
    } else {
        coverage_carry = (frag_cov & 8u) != 0u;
        if cvg_dst == 0u || cvg_dst == 1u {
            // Clamp or Wrap without image_read_en writes pixel_coverage directly
            out_cov = frag_cov;
        } else if cvg_dst == 2u {
            // Full
            out_cov = 8u;
        } else {
            // Save
            out_cov = dst_cov;
        }
    }

    if color_on_cvg && !coverage_carry {
        let stored_cov = (out_cov - 1u) & 7u;
        if op.target_format == 0u {
            let hw = (existing & 0xfffeu) | ((stored_cov >> 2u) & 1u);
            rdp_color_cov[idx] = hw | (out_cov << 16u);
        } else {
            rdp_color_cov[idx] = (existing & 0xffffff1fu) | (stored_cov << 5u);
            rdp_color_cov[op.target_pixels + idx] = out_cov;
        }
        return;
    }

    // Admitted OneCycle/TwoCycle GPU blender plans are PassSrcOpaque (writes alpha=255 on RGBA32).
    if op.target_format == 0u {
        rdp_color_cov[idx] = pack_rgba16_from_u8(r, g, b, out_cov);
    } else {
        rdp_color_cov[idx] = pack_rgba32_word(r, g, b, 255u);
        rdp_color_cov[op.target_pixels + idx] = out_cov;
    }
}
