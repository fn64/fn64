// GPU-resident RDP tile rasterizer compute shaders (`FillRectangle` + `TextureRectangle` + `RawTriangle`).
//
// Operates on device-resident `u32`-packed `color_cov` and `depth` storage buffers:
// - Rgba16 (`target_pixels` words):
//     bits [0..16) = native RGBA5551 pixel (u16), bits [16..20) = exact 3-bit coverage (1..=8)
// - Rgba32 (`2 * target_pixels` words):
//     `rdp_color_cov[idx]` = big-endian 32-bit R<<24 | G<<16 | B<<8 | A
//     `rdp_color_cov[target_pixels + idx]` = exact 3-bit coverage (1..=8)
// - Depth (`target_pixels` words):
//     bits [0..18) = 18-bit working Z, bits [18..22) = 4-bit encoded DeltaZ exponent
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
const TEXRECT_FLAG_COPY_RGBA16_ALPHA_BIT: u32 = 1u << 13u;

const TRI_FLAG_LEFT_MAJOR: u32 = 1u << 0u;
const TRI_FLAG_BILERP: u32 = 1u << 1u;
const TRI_FLAG_CYCLE_SHIFT: u32 = 2u;
const TRI_FLAG_ALPHA_COMPARE_THRESHOLD: u32 = 1u << 4u;
const TRI_FLAG_ALPHA_CVG_SEL: u32 = 1u << 5u;
const TRI_FLAG_CVG_X_ALPHA: u32 = 1u << 6u;
const TRI_FLAG_CVG_DST_SHIFT: u32 = 7u;
const TRI_FLAG_IMAGE_READ_EN: u32 = 1u << 9u;
const TRI_FLAG_FORCE_BLEND: u32 = 1u << 10u;
const TRI_FLAG_AA_EN: u32 = 1u << 11u;
const TRI_FLAG_COLOR_ON_CVG: u32 = 1u << 12u;
const TRI_FLAG_HAS_SHADE: u32 = 1u << 13u;
const TRI_FLAG_HAS_TEX: u32 = 1u << 14u;
const TRI_FLAG_PERSPECTIVE: u32 = 1u << 15u;
const TRI_FLAG_Z_CMP: u32 = 1u << 16u;
const TRI_FLAG_Z_UPD: u32 = 1u << 17u;
const TRI_FLAG_Z_SRC_PRIM: u32 = 1u << 18u;
const TRI_FLAG_Z_MODE_SHIFT: u32 = 19u;
const FLAG_RGB_DITHER_SHIFT: u32 = 22u;

const RDP_STATUS_UNSUPPORTED_INTER_CVG_ADJUST: u32 = 0x100u;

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
    lod_fraction: f32,
    lod_mode_min: u32,
    _pad2: u32,
}

struct RdpAttributePlane {
    base: i32,
    dx: i32,
    de: i32,
    dy: i32,
}

struct RdpRawTriangleOpUniform {
    target_width: u32,
    target_format: u32, // 0 = Rgba16, 1 = Rgba32
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
    target_pixels: u32,
    flags: u32,
    yl: i32,
    ym: i32,
    yh: i32,
    xl: i32,
    xh: i32,
    xm: i32,
    dxldy: i32,
    dxhdy: i32,
    dxmdy: i32,
    tmem_state_idx: u32,
    blend_alpha_threshold: u32,
    combine_word0: u32,
    combine_word1: u32,
    prim_lod_frac: f32,
    prim_z_working: u32,
    depth_delta_z: u32,
    prim_color: vec4<f32>,
    env_color: vec4<f32>,
    // 0..3 = R,G,B,A shade; 4..6 = S,T,W texture; 7 = Z depth
    planes: array<RdpAttributePlane, 8>,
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
var<storage, read_write> rdp_depth: array<u32>;
@group(1) @binding(2)
var<storage, read> rdp_ops: array<u32>;
@group(1) @binding(3)
var<storage, read_write> rdp_status: atomic<u32>;
@group(2) @binding(0)
var<uniform> rdp_dispatch: RdpDispatchIndex;

fn load_fill_op(base: u32) -> RdpFillRectOpUniform {
    return RdpFillRectOpUniform(
        rdp_ops[base + 0u],
        rdp_ops[base + 1u],
        rdp_ops[base + 2u],
        rdp_ops[base + 3u],
        rdp_ops[base + 4u],
        rdp_ops[base + 5u],
        rdp_ops[base + 6u],
        rdp_ops[base + 7u],
    );
}

fn load_texrect_op(base: u32) -> RdpTexRectOpUniform {
    return RdpTexRectOpUniform(
        rdp_ops[base + 0u],
        rdp_ops[base + 1u],
        rdp_ops[base + 2u],
        rdp_ops[base + 3u],
        rdp_ops[base + 4u],
        rdp_ops[base + 5u],
        rdp_ops[base + 6u],
        rdp_ops[base + 7u],
        bitcast<i32>(rdp_ops[base + 8u]),
        bitcast<i32>(rdp_ops[base + 9u]),
        bitcast<i32>(rdp_ops[base + 10u]),
        bitcast<i32>(rdp_ops[base + 11u]),
        bitcast<i32>(rdp_ops[base + 12u]),
        bitcast<i32>(rdp_ops[base + 13u]),
        rdp_ops[base + 14u],
        rdp_ops[base + 15u],
        rdp_ops[base + 16u],
        rdp_ops[base + 17u],
        rdp_ops[base + 18u],
        bitcast<f32>(rdp_ops[base + 19u]),
        vec4<f32>(
            bitcast<f32>(rdp_ops[base + 20u]),
            bitcast<f32>(rdp_ops[base + 21u]),
            bitcast<f32>(rdp_ops[base + 22u]),
            bitcast<f32>(rdp_ops[base + 23u]),
        ),
        vec4<f32>(
            bitcast<f32>(rdp_ops[base + 24u]),
            bitcast<f32>(rdp_ops[base + 25u]),
            bitcast<f32>(rdp_ops[base + 26u]),
            bitcast<f32>(rdp_ops[base + 27u]),
        ),
        rdp_ops[base + 28u],
        bitcast<f32>(rdp_ops[base + 29u]),
        rdp_ops[base + 30u],
        0u,
    );
}

fn load_plane(base: u32) -> RdpAttributePlane {
    return RdpAttributePlane(
        bitcast<i32>(rdp_ops[base + 0u]),
        bitcast<i32>(rdp_ops[base + 1u]),
        bitcast<i32>(rdp_ops[base + 2u]),
        bitcast<i32>(rdp_ops[base + 3u]),
    );
}

fn load_tri_op(base: u32) -> RdpRawTriangleOpUniform {
    var planes: array<RdpAttributePlane, 8>;
    for (var i = 0u; i < 8u; i += 1u) {
        planes[i] = load_plane(base + 32u + i * 4u);
    }
    return RdpRawTriangleOpUniform(
        rdp_ops[base + 0u],
        rdp_ops[base + 1u],
        rdp_ops[base + 2u],
        rdp_ops[base + 3u],
        rdp_ops[base + 4u],
        rdp_ops[base + 5u],
        rdp_ops[base + 6u],
        rdp_ops[base + 7u],
        bitcast<i32>(rdp_ops[base + 8u]),
        bitcast<i32>(rdp_ops[base + 9u]),
        bitcast<i32>(rdp_ops[base + 10u]),
        bitcast<i32>(rdp_ops[base + 11u]),
        bitcast<i32>(rdp_ops[base + 12u]),
        bitcast<i32>(rdp_ops[base + 13u]),
        bitcast<i32>(rdp_ops[base + 14u]),
        bitcast<i32>(rdp_ops[base + 15u]),
        bitcast<i32>(rdp_ops[base + 16u]),
        rdp_ops[base + 17u],
        rdp_ops[base + 18u],
        rdp_ops[base + 19u],
        rdp_ops[base + 20u],
        bitcast<f32>(rdp_ops[base + 21u]),
        rdp_ops[base + 22u],
        rdp_ops[base + 23u],
        vec4<f32>(
            bitcast<f32>(rdp_ops[base + 24u]),
            bitcast<f32>(rdp_ops[base + 25u]),
            bitcast<f32>(rdp_ops[base + 26u]),
            bitcast<f32>(rdp_ops[base + 27u]),
        ),
        vec4<f32>(
            bitcast<f32>(rdp_ops[base + 28u]),
            bitcast<f32>(rdp_ops[base + 29u]),
            bitcast<f32>(rdp_ops[base + 30u]),
            bitcast<f32>(rdp_ops[base + 31u]),
        ),
        planes,
    );
}

@compute @workgroup_size(8, 8, 1)
fn rdp_fill_rect_u32(@builtin(global_invocation_id) gid: vec3<u32>) {
    let op = load_fill_op(rdp_dispatch.op_index);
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

fn rgb_dither_threshold(mode: u32, x: u32, y: u32) -> u32 {
    let cell = ((y & 3u) << 2u) | (x & 3u);
    if mode == 1u {
        let table = array<u32, 16>(
            0u, 6u, 1u, 7u,
            4u, 2u, 5u, 3u,
            3u, 5u, 2u, 4u,
            7u, 1u, 6u, 0u,
        );
        return table[cell];
    }
    let table = array<u32, 16>(
        0u, 4u, 1u, 5u,
        4u, 0u, 5u, 1u,
        3u, 7u, 2u, 6u,
        7u, 3u, 6u, 2u,
    );
    return table[cell];
}

fn dither_rgb_channel(channel: u32, threshold: u32) -> u32 {
    if (channel & 7u) > threshold {
        return min((channel & 0xf8u) + 8u, 255u);
    }
    return channel;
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

// The fragment's coverage after `CVG_X_ALPHA` (`0..=8`), or `0xffffffffu` when
// discarded by `AA_EN` zero-coverage kill or alpha compare (paraLLEl-RDP
// `memory_interfacing.h:526`, `shading.h:338-350`).
const FRAG_DISCARDED: u32 = 0xffffffffu;

fn surviving_fragment_coverage(
    prim_cov: u32,
    a: u32,
    flags: u32,
    blend_alpha_threshold: u32,
) -> u32 {
    let aa_en = (flags & TEXRECT_FLAG_AA_EN) != 0u;
    var frag_cov = prim_cov;
    if (flags & TEXRECT_FLAG_CVG_X_ALPHA) != 0u {
        // Matches `Coverage::times_alpha`: `(count * alpha + 127) / 255`.
        frag_cov = min((frag_cov * a + 127u) / 255u, 8u);
    }
    if aa_en && frag_cov == 0u {
        return FRAG_DISCARDED;
    }
    var compare_alpha = a;
    if (flags & TEXRECT_FLAG_ALPHA_CVG_SEL) != 0u {
        // Matches `Coverage::alpha`: `(count * 255 + 4) / 8`.
        compare_alpha = (frag_cov * 255u + 4u) / 8u;
    }
    if (flags & TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD) != 0u && compare_alpha < blend_alpha_threshold {
        return FRAG_DISCARDED;
    }
    return frag_cov;
}

// Shared post-combiner fragment terminal for OneCycle/TwoCycle pass-through ops.
// Returns true iff color/depth should commit (used by Z_UPD).
fn write_one_or_two_cycle_fragment(
    idx: u32,
    x: u32,
    y: u32,
    target_format: u32,
    target_pixels: u32,
    r_in: u32,
    g_in: u32,
    b_in: u32,
    a_in: u32,
    prim_cov: u32,
    flags: u32,
    blend_alpha_threshold: u32,
) -> bool {
    let frag_cov = surviving_fragment_coverage(prim_cov, a_in, flags, blend_alpha_threshold);
    if frag_cov == FRAG_DISCARDED {
        return false;
    }

    let existing = rdp_color_cov[idx];
    let dst_cov = select(
        rdp_color_cov[target_pixels + idx],
        (existing >> 16u) & 0xfu,
        target_format == 0u,
    );
    let image_read_en = (flags & TEXRECT_FLAG_IMAGE_READ_EN) != 0u;
    let force_blend = (flags & TEXRECT_FLAG_FORCE_BLEND) != 0u;
    let aa_en = (flags & TEXRECT_FLAG_AA_EN) != 0u;
    let color_on_cvg = (flags & TEXRECT_FLAG_COLOR_ON_CVG) != 0u;
    let cvg_dst = (flags >> TEXRECT_FLAG_CVG_DST_SHIFT) & 3u;

    // IM_RD clear reads memory coverage as 8 (paraLLEl-RDP
    // decode_memory_color); every other rule is the same.
    let mem_cov = select(8u, dst_cov, image_read_en);
    let sum = frag_cov + mem_cov;
    let coverage_carry = sum > 8u;
    let blend_en = force_blend || (aa_en && !coverage_carry);
    var out_cov = 8u;
    if cvg_dst == 0u {
        let clamped = select(frag_cov, min(sum, 8u), blend_en);
        out_cov = select(clamped, 8u, clamped == 0u);
    } else if cvg_dst == 1u {
        let wrapped = select(sum, sum - 8u, coverage_carry);
        out_cov = select(wrapped, 8u, wrapped == 0u);
    } else if cvg_dst == 2u {
        out_cov = 8u;
    } else {
        out_cov = mem_cov;
    }

    if color_on_cvg && !coverage_carry {
        let stored_cov = (out_cov - 1u) & 7u;
        if target_format == 0u {
            let hw = (existing & 0xfffeu) | ((stored_cov >> 2u) & 1u);
            rdp_color_cov[idx] = hw | (out_cov << 16u);
        } else {
            rdp_color_cov[idx] = (existing & 0xffffff1fu) | (stored_cov << 5u);
            rdp_color_cov[target_pixels + idx] = out_cov;
        }
        return true;
    }

    var r = r_in;
    var g = g_in;
    var b = b_in;
    // Admitted OneCycle/TwoCycle GPU blender plans are PassSrcOpaque (alpha
    // 255). RGBA32 alpha keeps five bits beside the stored coverage
    // (fn64-render-reference `framebuffer_io.rs:301`).
    if target_format == 0u {
        let rgb_dither = (flags >> FLAG_RGB_DITHER_SHIFT) & 3u;
        if rgb_dither != 0u {
            let threshold = rgb_dither_threshold(rgb_dither, x, y);
            r = dither_rgb_channel(r, threshold);
            g = dither_rgb_channel(g, threshold);
            b = dither_rgb_channel(b, threshold);
        }
        rdp_color_cov[idx] = pack_rgba16_from_u8(r, g, b, out_cov);
    } else {
        rdp_color_cov[idx] = pack_rgba32_word(r, g, b, (((out_cov - 1u) & 7u) << 5u) | (255u >> 3u));
        rdp_color_cov[target_pixels + idx] = out_cov;
    }
    return true;
}

fn texrect_lod_fraction(
    raw_s: i32,
    raw_t: i32,
    s_idx: i32,
    t_idx: i32,
    op: RdpTexRectOpUniform,
) -> f32 {
    if (op.lod_mode_min & 4u) == 0u {
        return op.lod_fraction;
    }
    let next_s = wrap_s10_5_i16(op.s_start + div_euclid_i32(op.s_delta * (s_idx + 1), op.s_div));
    let next_t = wrap_s10_5_i16(op.t_start + div_euclid_i32(op.t_delta * (t_idx + 1), op.t_div));
    let ds = wrap_s10_5_i16(next_s - raw_s);
    let dt = wrap_s10_5_i16(next_t - raw_t);
    let abs_s = ds ^ (ds >> 31u);
    let abs_t = dt ^ (dt >> 31u);
    let max_d = max(abs_s, abs_t);
    let detail = op.lod_mode_min & 3u;
    let min_lod = i32((op.lod_mode_min >> 8u) & 31u);
    var lod_frac: i32;
    if max_d >= 0x4000 {
        lod_frac = 255;
    } else if max_d < 32 {
        if detail == 0u {
            lod_frac = 255;
        } else {
            lod_frac = (max(min_lod, max_d) << 3u) - select(0, 256, detail == 1u);
        }
    } else if detail == 0u {
        lod_frac = 255;
    } else {
        let mip_base = 31u - countLeadingZeros(u32(max_d >> 5u));
        lod_frac = ((max_d << 3u) >> mip_base) & 255;
    }
    return f32(lod_frac) / 256.0;
}

@compute @workgroup_size(8, 8, 1)
fn rdp_texrect_u32(@builtin(global_invocation_id) gid: vec3<u32>) {
    let op = load_texrect_op(rdp_dispatch.op_index);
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
        inputs.tex_val1 = sample.color;
        inputs.prim_color = op.prim_color;
        inputs.shade_color = vec4<f32>(0.0);
        inputs.env_color = op.env_color;
        inputs.key_center = vec3<f32>(0.0);
        inputs.key_scale = vec3<f32>(0.0);
        inputs.lod_fraction = texrect_lod_fraction(raw_s, raw_t, s_idx, t_idx, op);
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
    let a = float_to_u8_rdp(color.a);

    let x = op.x0 + gid.x;
    let y = op.y0 + gid.y;
    let idx = y * op.target_width + x;

    // Copy cycle: alpha compare only, always writes Coverage::FULL; RGBA32
    // alpha keeps five bits beside that coverage. Programming Manual 15.5.4:
    // RGBA16 sources key on their single alpha bit (`a != 0u`), ignoring
    // `blend_alpha_threshold`.
    if cycle_mode == 0u {
        if (op.flags & TEXRECT_FLAG_ALPHA_COMPARE_THRESHOLD) != 0u {
            let failed = select(
                a < op.blend_alpha_threshold,
                a == 0u,
                (op.flags & TEXRECT_FLAG_COPY_RGBA16_ALPHA_BIT) != 0u,
            );
            if failed {
                return;
            }
        }
        if op.target_format == 0u {
            rdp_color_cov[idx] = pack_rgba16_from_u8(r, g, b, 8u);
        } else {
            rdp_color_cov[idx] = pack_rgba32_word(r, g, b, 0xe0u | (a >> 3u));
            rdp_color_cov[op.target_pixels + idx] = 8u;
        }
        return;
    }

    let _wrote = write_one_or_two_cycle_fragment(
        idx,
        x,
        y,
        op.target_format,
        op.target_pixels,
        r,
        g,
        b,
        a,
        8u,
        op.flags,
        op.blend_alpha_threshold,
    );
}

// --- RawTriangle exact 64-bit fixed-point edge walking, attribute spans & depth ---

struct RdpI64 {
    lo: u32,
    hi: i32,
}

fn rdp_i64_from_i32(value: i32) -> RdpI64 {
    return RdpI64(u32(value), select(0, -1, value < 0));
}

fn rdp_i64_add(a: RdpI64, b: RdpI64) -> RdpI64 {
    let lo = a.lo + b.lo;
    let carry = select(0u, 1u, lo < a.lo);
    return RdpI64(lo, bitcast<i32>(u32(a.hi) + u32(b.hi) + carry));
}

fn rdp_i64_neg(value: RdpI64) -> RdpI64 {
    let lo = ~value.lo + 1u;
    let carry = select(0u, 1u, lo == 0u);
    return RdpI64(lo, bitcast<i32>(~u32(value.hi) + carry));
}

fn rdp_i64_sub(a: RdpI64, b: RdpI64) -> RdpI64 {
    return rdp_i64_add(a, rdp_i64_neg(b));
}

fn rdp_unsigned_mul_32(a: u32, b: u32) -> RdpI64 {
    let a0 = a & 0xffffu;
    let a1 = a >> 16u;
    let b0 = b & 0xffffu;
    let b1 = b >> 16u;
    let p0 = a0 * b0;
    let p1 = a0 * b1;
    let p2 = a1 * b0;
    let p3 = a1 * b1;
    let middle = (p0 >> 16u) + (p1 & 0xffffu) + (p2 & 0xffffu);
    let lo = (p0 & 0xffffu) | (middle << 16u);
    let hi = p3 + (p1 >> 16u) + (p2 >> 16u) + (middle >> 16u);
    return RdpI64(lo, bitcast<i32>(hi));
}

fn rdp_i64_mul_i32(a: i32, b: i32) -> RdpI64 {
    let mag_a = select(u32(a), ~u32(a) + 1u, a < 0);
    let mag_b = select(u32(b), ~u32(b) + 1u, b < 0);
    let mag = rdp_unsigned_mul_32(mag_a, mag_b);
    if (a < 0) != (b < 0) {
        return rdp_i64_neg(mag);
    }
    return mag;
}

fn rdp_i64_floor_div_8(value: RdpI64) -> RdpI64 {
    return RdpI64((value.lo >> 3u) | (u32(value.hi) << 29u), value.hi >> 3u);
}

fn rdp_i64_less(a: RdpI64, b: RdpI64) -> bool {
    return a.hi < b.hi || (a.hi == b.hi && a.lo < b.lo);
}

fn rdp_edge_x(base: i32, slope: i32, delta_y_eighth: i32) -> RdpI64 {
    return rdp_i64_add(rdp_i64_from_i32(base), rdp_i64_floor_div_8(rdp_i64_mul_i32(slope, delta_y_eighth)));
}

fn rdp_pixel_sample_x(x: u32, offset_eighth: i32) -> RdpI64 {
    return rdp_i64_from_i32((i32(x) * 8 + offset_eighth) * 8192);
}

fn rdp_sample_columns(offset_y: i32) -> vec2<i32> {
    return select(vec2<i32>(3, 7), vec2<i32>(1, 5), offset_y == 1 || offset_y == 5);
}

struct RdpCovered {
    count: u32,
    first_bit: u32,
}

fn rdp_find_covered(op: RdpRawTriangleOpUniform, x: u32, y: u32) -> RdpCovered {
    let sample_y_offsets = array<i32, 4>(1, 3, 5, 7);
    let high_origin_eighth = (op.yh & ~3) * 2;
    let middle_eighth = op.ym * 2;
    let yh_eighth = op.yh * 2;
    let yl_eighth = op.yl * 2;
    let left_major = (op.flags & TRI_FLAG_LEFT_MAJOR) != 0u;
    var count = 0u;
    var first_bit = 0u;
    for (var row = 0u; row < 4u; row += 1u) {
        let offset_y = sample_y_offsets[row];
        let sample_y_eighth = i32(y) * 8 + offset_y;
        if sample_y_eighth < yh_eighth || sample_y_eighth >= yl_eighth {
            continue;
        }
        let major = rdp_edge_x(op.xh, op.dxhdy, sample_y_eighth - high_origin_eighth);
        var minor: RdpI64;
        if sample_y_eighth < middle_eighth {
            minor = rdp_edge_x(op.xm, op.dxmdy, sample_y_eighth - high_origin_eighth);
        } else {
            minor = rdp_edge_x(op.xl, op.dxldy, sample_y_eighth - middle_eighth);
        }
        var left = minor;
        var right = major;
        if left_major {
            left = major;
            right = minor;
        }
        let cols = rdp_sample_columns(offset_y);
        let sx0 = rdp_pixel_sample_x(x, cols.x);
        if !rdp_i64_less(sx0, left) && rdp_i64_less(sx0, right) {
            if count == 0u {
                first_bit = 2u * row;
            }
            count += 1u;
        }
        let sx1 = rdp_pixel_sample_x(x, cols.y);
        if !rdp_i64_less(sx1, left) && rdp_i64_less(sx1, right) {
            if count == 0u {
                first_bit = 2u * row + 1u;
            }
            count += 1u;
        }
    }
    return RdpCovered(count, first_bit);
}

struct RdpColorSpan {
    y_delta: i32,
    x_delta: i32,
    x_fraction: i32,
    do_offset: bool,
}

fn rdp_color_span(op: RdpRawTriangleOpUniform, x: u32, y: u32) -> RdpColorSpan {
    let y_delta = i32(y) - (op.yh >> 2u);
    let slope = op.dxhdy >> 3u;
    let left_major = (op.flags & TRI_FLAG_LEFT_MAJOR) != 0u;
    let do_offset = left_major == (op.dxhdy < 0);
    let xh_half = (op.xh >> 1u) + y_delta * (slope << 2u) + select(0, 3 * slope, do_offset);
    return RdpColorSpan(y_delta, i32(x) - (xh_half >> 15u), (xh_half >> 7u) & 255, do_offset);
}

fn rdp_span_value(span: RdpColorSpan, plane: RdpAttributePlane) -> i32 {
    let de_high = plane.de & ~511;
    let dy_high = plane.dy & ~511;
    let correction = select(0, de_high - (de_high >> 2u) - dy_high + (dy_high >> 2u), span.do_offset);
    let row_base = (plane.base + plane.de * span.y_delta) & ~511;
    let latched = (row_base + correction - span.x_fraction * ((plane.dx >> 8u) & ~1)) & ~1023;
    return latched + (plane.dx & ~31) * span.x_delta;
}

fn rdp_shade_channel(span: RdpColorSpan, plane: RdpAttributePlane, first_bit: u32) -> f32 {
    let y_offset = i32(first_bit >> 1u);
    let x_offset = i32((first_bit & 1u) << 1u) + (y_offset & 1);
    let sum = ((rdp_span_value(span, plane) >> 14u) << 2u)
        + x_offset * (plane.dx >> 14u) + y_offset * (plane.dy >> 14u);
    let snapped_i16 = (sum << 16u) >> 16u;
    let biased = (snapped_i16 >> 4u) - 128;
    let signed_nine = (biased << 23u) >> 23u;
    return f32(clamp(signed_nine + 128, 0, 255)) / 255.0;
}

fn rdp_perspective_coord(numerator: i32, denominator: i32) -> i32 {
    if numerator == 0 {
        return 0;
    }
    let negative = (numerator < 0) != (denominator < 0);
    let n = u32(abs(f32(numerator)));
    let d = u32(abs(f32(denominator)));
    if n >= d {
        return select(32767, -32768, negative);
    }
    let k = u32(round((f32(n) / f32(d)) * 32768.0));
    if k == 0u {
        return 0;
    }
    let scaled = RdpI64(n << 15u, i32(n >> 17u));
    let deficit = rdp_i64_sub(rdp_unsigned_mul_32(k, d), scaled);
    let ceil_log2 = 32u - countLeadingZeros(k - 1u);
    let half_spacing_times_d = d >> (25u - ceil_log2);
    let below_midpoint = rdp_i64_less(RdpI64(half_spacing_times_d, 0), deficit);
    let magnitude = i32(k - u32(below_midpoint));
    return select(min(magnitude, 32767), -magnitude, negative);
}

// Matches `triangle_span::texture_coordinates_s10_5` non-perspective arm (`PLANE_TO_TEXEL = 65536.0`).
fn rdp_affine_coord(value: i32) -> i32 {
    let f = f32(value) / 65536.0;
    return i32(clamp(trunc(f), -32768.0, 32767.0));
}

// Non-wrapping 64-bit depth span matching `AttributeSpanRow::interpolate_depth`.
fn rdp_span_value_depth_i64(span: RdpColorSpan, plane: RdpAttributePlane) -> RdpI64 {
    let de_high = plane.de & ~511;
    let dy_high = plane.dy & ~511;
    var deriv_corr = RdpI64(0u, 0);
    if span.do_offset {
        let de64 = rdp_i64_from_i32(de_high);
        let de64_q = rdp_i64_from_i32(de_high >> 2u);
        let dy64 = rdp_i64_from_i32(dy_high);
        let dy64_q = rdp_i64_from_i32(dy_high >> 2u);
        deriv_corr = rdp_i64_add(rdp_i64_sub(de64, de64_q), rdp_i64_sub(dy64_q, dy64));
    }
    let x_frac_corr = rdp_i64_mul_i32(span.x_fraction, (plane.dx >> 8u) & ~1);
    let row_base = rdp_i64_add(rdp_i64_from_i32(plane.base), rdp_i64_mul_i32(plane.de, span.y_delta));
    let row_base_masked = RdpI64(row_base.lo & ~511u, row_base.hi);
    let pre_latch = rdp_i64_sub(rdp_i64_add(row_base_masked, deriv_corr), x_frac_corr);
    let latched = RdpI64(pre_latch.lo & ~1023u, pre_latch.hi);
    let x_step = rdp_i64_mul_i32(plane.dx & ~31, span.x_delta);
    return rdp_i64_add(latched, x_step);
}

// Matches `triangle_span::AttributeSpanRow::depth_working_z`.
fn rdp_depth_working_z(span: RdpColorSpan, plane: RdpAttributePlane, first_bit: u32) -> u32 {
    let y_offset = i32(first_bit >> 1u);
    let x_offset = i32((first_bit & 1u) << 1u) + (y_offset & 1);
    let base_val = rdp_span_value_depth_i64(span, plane);
    let offset_sum = rdp_i64_add(rdp_i64_mul_i32(x_offset, plane.dx), rdp_i64_mul_i32(y_offset, plane.dy));
    let offset_q16 = RdpI64((offset_sum.lo >> 2u) | (u32(offset_sum.hi) << 30u), offset_sum.hi >> 2u);
    let sample_q16 = rdp_i64_add(base_val, offset_q16);
    if sample_q16.hi < 0 || (sample_q16.hi == 0 && sample_q16.lo == 0u) {
        return 0u;
    }
    // Positive sample_q16: rounded = (sample_q16 * 8 + 32768) / 65536 = (sample_q16 + 4096) >> 13
    let biased = rdp_i64_add(sample_q16, RdpI64(4096u, 0));
    let shifted_hi = biased.hi >> 13u;
    if shifted_hi > 0 {
        return 0x3ffffu;
    }
    let shifted_lo = (biased.lo >> 13u) | (u32(biased.hi) << 19u);
    return min(shifted_lo, 0x3ffffu);
}

fn rdp_encode_delta_z(dz: u32) -> u32 {
    if dz == 0u {
        return 0u;
    }
    return min(31u - countLeadingZeros(dz), 15u);
}

fn rdp_quantize_z_working(z_in: u32) -> u32 {
    let z = min(z_in, 0x3ffffu);
    var shift = 0u;
    var add_base = 0x3f800u;
    if z <= 0x1ffffu {
        shift = 6u;
        add_base = 0x00000u;
    } else if z <= 0x2ffffu {
        shift = 5u;
        add_base = 0x20000u;
    } else if z <= 0x37fffu {
        shift = 4u;
        add_base = 0x30000u;
    } else if z <= 0x3bfffu {
        shift = 3u;
        add_base = 0x38000u;
    } else if z <= 0x3dfffu {
        shift = 2u;
        add_base = 0x3c000u;
    } else if z <= 0x3efffu {
        shift = 1u;
        add_base = 0x3e000u;
    } else if z <= 0x3f7ffu {
        shift = 0u;
        add_base = 0x3f000u;
    }
    let mantissa = (z - add_base) >> shift;
    return (mantissa << shift) + add_base;
}

@compute @workgroup_size(8, 8, 1)
fn rdp_raw_triangle_u32(@builtin(global_invocation_id) gid: vec3<u32>) {
    let op = load_tri_op(rdp_dispatch.op_index);
    if gid.x >= op.width || gid.y >= op.height {
        return;
    }
    let x = op.x0 + gid.x;
    let y = op.y0 + gid.y;
    let covered = rdp_find_covered(op, x, y);
    // Match AttributeSampleRow::fragment_mask before shading or depth writes.
    if covered.count == 0u || ((op.flags & TRI_FLAG_AA_EN) == 0u && covered.first_bit != 0u) {
        return;
    }

    let span = rdp_color_span(op, x, y);
    var shade_color = vec4<f32>(0.0);
    if (op.flags & TRI_FLAG_HAS_SHADE) != 0u {
        shade_color = vec4<f32>(
            rdp_shade_channel(span, op.planes[0], covered.first_bit),
            rdp_shade_channel(span, op.planes[1], covered.first_bit),
            rdp_shade_channel(span, op.planes[2], covered.first_bit),
            rdp_shade_channel(span, op.planes[3], covered.first_bit),
        );
    }

    var tex_val0 = vec4<f32>(0.0);
    if (op.flags & TRI_FLAG_HAS_TEX) != 0u {
        tmem_state_index = op.tmem_state_idx;
        let s_val = rdp_span_value(span, op.planes[4]);
        let t_val = rdp_span_value(span, op.planes[5]);
        var raw_s = 0;
        var raw_t = 0;
        if (op.flags & TRI_FLAG_PERSPECTIVE) != 0u {
            let w_val = rdp_span_value(span, op.planes[6]);
            raw_s = rdp_perspective_coord(s_val, w_val);
            raw_t = rdp_perspective_coord(t_val, w_val);
        } else {
            raw_s = rdp_affine_coord(s_val);
            raw_t = rdp_affine_coord(t_val);
        }
        var sample: TmemSampleResult;
        if (op.flags & TRI_FLAG_BILERP) != 0u {
            sample = sample_committed_rgba16_three_nearest_bound(raw_s, raw_t);
        } else {
            sample = sample_committed_rgba16_point_bound(raw_s, raw_t);
        }
        if sample.status != TMEM_SAMPLE_STATUS_OK {
            atomicMin(&rdp_status, sample.status);
            return;
        }
        tex_val0 = sample.color;
    }

    let idx = y * op.target_width + x;
    let params = CombineParams(op.combine_word0, op.combine_word1);
    var inputs: CombinerInputs;
    inputs.tex_val0 = tex_val0;
    inputs.tex_val1 = vec4<f32>(0.0);
    inputs.prim_color = op.prim_color;
    inputs.shade_color = shade_color;
    inputs.env_color = op.env_color;
    inputs.key_center = vec3<f32>(0.0);
    inputs.key_scale = vec3<f32>(0.0);
    inputs.lod_fraction = 0.0;
    inputs.prim_lod_frac = op.prim_lod_frac;
    inputs.noise = 0.0;
    inputs.k4 = 0.0;
    inputs.k5 = 0.0;
    let cycle_mode = (op.flags >> TRI_FLAG_CYCLE_SHIFT) & 3u;
    var color = vec4<f32>(0.0);
    if cycle_mode == 1u {
        color = run_one_cycle(params, inputs).combiner_color;
    } else {
        color = run_two_cycle(params, inputs).combiner_color;
    }

    let r = float_to_u8_rdp(color.r);
    let g = float_to_u8_rdp(color.g);
    let b = float_to_u8_rdp(color.b);
    let a = float_to_u8_rdp(color.a);

    // Hardware applies CVG_X_ALPHA and AA_EN zero-coverage kill before the
    // depth test (paraLLEl-RDP `shading.h:338-350`, `memory_interfacing.h:516`).
    var eff_cov = covered.count;
    if (op.flags & TRI_FLAG_CVG_X_ALPHA) != 0u {
        eff_cov = min((eff_cov * a + 127u) / 255u, 8u);
    }
    if (op.flags & TRI_FLAG_AA_EN) != 0u && eff_cov == 0u {
        return;
    }

    let z_cmp = (op.flags & TRI_FLAG_Z_CMP) != 0u;
    let z_upd = (op.flags & TRI_FLAG_Z_UPD) != 0u;
    var frag_z = 0u;
    let frag_dz = op.depth_delta_z & 0xffffu;
    if z_cmp || z_upd {
        if (op.flags & TRI_FLAG_Z_SRC_PRIM) != 0u {
            frag_z = min(op.prim_z_working, 0x3ffffu);
        } else {
            frag_z = rdp_depth_working_z(span, op.planes[7], covered.first_bit);
        }
    }

    // Set when Z alone would refuse an interpenetrating fragment with IM_RD
    // clear; the refusal waits for alpha-compare discard checks.
    var inter_refusal_pending = false;
    if z_cmp {
        let depth_word = rdp_depth[idx];
        let mem_z = depth_word & 0x3ffffu;
        let mem_dz_exp = (depth_word >> 18u) & 0xfu;
        let mem_dz = 1u << mem_dz_exp;
        let dz_max = max(frag_dz, mem_dz);
        let memory_is_max = mem_z >= 0x3ffffu;
        let farther = (frag_z + dz_max) >= mem_z;
        let nearer = frag_z <= (mem_z + dz_max);
        let in_front = frag_z < mem_z;

        let im_rd = (op.flags & TRI_FLAG_IMAGE_READ_EN) != 0u;
        // IM_RD clear reads memory coverage as 8 (paraLLEl-RDP
        // decode_memory_color).
        var mem_cov = 8u;
        if im_rd {
            let existing = rdp_color_cov[idx];
            mem_cov = select(
                rdp_color_cov[op.target_pixels + idx],
                (existing >> 16u) & 0xfu,
                op.target_format == 0u,
            );
        }
        let im_rd_wraps = (eff_cov + mem_cov) > 8u;

        let z_mode = (op.flags >> TRI_FLAG_Z_MODE_SHIFT) & 3u;
        // With IM_RD set every wrapping interpenetrating fragment refuses
        // here, before the discard checks.
        if z_mode == 1u && im_rd && im_rd_wraps {
            atomicMin(&rdp_status, RDP_STATUS_UNSUPPORTED_INTER_CVG_ADJUST);
            return;
        }
        var passes = false;
        if z_mode == 1u && im_rd_wraps && in_front && farther {
            inter_refusal_pending = true;
            passes = true;
        } else if z_mode <= 1u {
            // Opaque / Interpenetrating
            passes = select(nearer, in_front, im_rd_wraps);
        } else if z_mode == 2u {
            // Translucent
            passes = in_front;
        } else {
            // Decal
            passes = farther && nearer && !memory_is_max;
        }
        if !passes {
            return;
        }
    }

    if inter_refusal_pending {
        let adjusted = surviving_fragment_coverage(
            covered.count, a, op.flags, op.blend_alpha_threshold,
        );
        if adjusted == FRAG_DISCARDED || adjusted == 0u {
            return;
        }
        // IM_RD clear: memory coverage is 8, so a surviving fragment wraps.
        atomicMin(&rdp_status, RDP_STATUS_UNSUPPORTED_INTER_CVG_ADJUST);
        return;
    }

    let wrote_color = write_one_or_two_cycle_fragment(
        idx,
        x,
        y,
        op.target_format,
        op.target_pixels,
        r,
        g,
        b,
        a,
        covered.count,
        op.flags,
        op.blend_alpha_threshold,
    );

    if wrote_color && z_upd {
        let qz = rdp_quantize_z_working(frag_z);
        let edz = rdp_encode_delta_z(frag_dz);
        // Bit 22 is DepthCellSource::DrawnPending.
        rdp_depth[idx] = (qz & 0x3ffffu) | ((edz & 0xfu) << 18u) | (1u << 22u);
    }
}
