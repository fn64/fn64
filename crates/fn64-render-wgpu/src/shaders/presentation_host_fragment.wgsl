// Fragment stage of the host-resolution replay, appended to the presentation
// triangle fragment's sampling half (`host_replay_fragment_wgsl`).
//
// Every host sample is fully covered and lands on fully covered memory, so
// `FORCE_BL` alone decides whether the last blender cycle runs. Both blender
// cycles are linear in the memory color, so any program reduces to
// `X + k * memory`: `X` goes out in rgb, `k` in alpha, and one fixed-function
// blend state (One, SrcAlpha) finishes it per sample.

// `host_replay.rs` writes one block per draw.
const HOST_TWO_CYCLE: u32 = 1u;
const HOST_COPY: u32 = 2u;
const HOST_LOD_TILES: u32 = 4u;
const HOST_TEXEL0: u32 = 8u;
const HOST_TEXEL1: u32 = 16u;
const HOST_FORCE_BLEND: u32 = 32u;
const HOST_ALPHA_COMPARE: u32 = 64u;
const HOST_ALPHA_NOISE: u32 = 128u;
const HOST_SOLID: u32 = 256u;
const HOST_KEEP_COLOR: u32 = 512u;
const HOST_COVERAGE_TIMES_ALPHA: u32 = 1024u;
const HOST_ALPHA_IS_COVERAGE: u32 = 2048u;
const HOST_ANTIALIAS: u32 = 4096u;
const HOST_LOD: u32 = 8192u;
const HOST_DETAIL: u32 = 16384u;
const HOST_FULL_COLOR_PRECISION: u32 = 32768u;
const HOST_PACKED_FILL: u32 = 65536u;

const HOST_TEX_FILTER_AUTHENTIC: u32 = 0u;
const HOST_TEX_FILTER_NEAREST: u32 = 1u;
const HOST_TEX_FILTER_BILINEAR: u32 = 2u;

const HOST_TILE_TABLE: u32 = 16u;
const HOST_TILE_WORDS: u32 = 20u;
/// Sub-S10.5 epsilon (1/256 of one 1/32-texel step) absorbing float
/// interpolation undershoot at exact texel boundaries without shifting any
/// real S10.5 coordinate.
const HOST_S10_5_SNAP_EPS: f32 = 1.0 / 256.0;

fn host_float(index: u32) -> f32 {
    return bitcast<f32>(framebuffer_color_snapshot[index]);
}

fn host_tile(index: u32) -> TileBindingParams {
    let at = HOST_TILE_TABLE + (index & 7u) * HOST_TILE_WORDS;
    return TileBindingParams(
        framebuffer_color_snapshot[at],
        framebuffer_color_snapshot[at + 1u],
        framebuffer_color_snapshot[at + 2u],
        framebuffer_color_snapshot[at + 3u],
        framebuffer_color_snapshot[at + 4u],
        framebuffer_color_snapshot[at + 5u],
        framebuffer_color_snapshot[at + 6u],
        framebuffer_color_snapshot[at + 7u],
        framebuffer_color_snapshot[at + 8u],
        framebuffer_color_snapshot[at + 9u],
        framebuffer_color_snapshot[at + 10u],
        framebuffer_color_snapshot[at + 11u],
        framebuffer_color_snapshot[at + 12u],
        framebuffer_color_snapshot[at + 13u],
        framebuffer_color_snapshot[at + 14u],
        framebuffer_color_snapshot[at + 15u],
        framebuffer_color_snapshot[at + 16u],
        framebuffer_color_snapshot[at + 17u],
        framebuffer_color_snapshot[at + 18u],
        framebuffer_color_snapshot[at + 19u],
    );
}

fn host_tmem_byte(address: u32) -> u32 {
    let word = tmem_bytes[address >> 2u];
    return (word >> ((address & 3u) * 8u)) & 0xffu;
}

// Every direct (non-palette) texel format, as `tmem/read.rs` addresses and
// `tmem/texel.rs` decodes them. A color-index tile with the TLUT off shows its
// index as intensity.
fn host_direct_texel(tile: TileBindingParams, column: u32, row: u32) -> vec4<f32> {
    let linear = tmem_indexed_linear_base(tile, column, row);
    let is_ia = tile.format == 3u;
    if tile.pixel_size == TMEM_PIXEL_SIZE_BITS32 {
        let low = tmem_indexed_byte_address(tile, linear, row);
        return vec4<f32>(
            f32(host_tmem_byte(low)),
            f32(host_tmem_byte(low + 1u)),
            f32(host_tmem_byte(low + 0x800u)),
            f32(host_tmem_byte(low + 0x801u)),
        ) / 255.0;
    }
    let byte = host_tmem_byte(tmem_rgba16_byte_address(tile, linear, row));
    if tile.pixel_size == TMEM_PIXEL_SIZE_BITS16 {
        let low = host_tmem_byte(tmem_rgba16_byte_address(tile, linear + 1u, row));
        if is_ia {
            return decode_ia16((byte << 8u) | low);
        }
        if tile.format == 4u {
            return vec4<f32>(f32(byte), f32(low), f32(byte), f32(low)) / 255.0;
        }
        return decode_rgba16((byte << 8u) | low);
    }
    var intensity = byte;
    var alpha = byte;
    if tile.pixel_size == TMEM_PIXEL_SIZE_BITS8 {
        if is_ia {
            intensity = (byte >> 4u) * 17u;
            alpha = (byte & 15u) * 17u;
        }
    } else {
        let nibble = select(byte & 15u, byte >> 4u, (column & 1u) == 0u);
        intensity = nibble * 17u;
        alpha = intensity;
        if is_ia {
            let i3 = nibble & 14u;
            intensity = (i3 << 4u) | (i3 << 1u) | (i3 >> 2u);
            alpha = (nibble & 1u) * 255u;
        } else if tile.format == 2u {
            intensity = ((tile.palette & 15u) << 4u) | nibble;
            alpha = intensity;
        }
    }
    let i = f32(intensity) / 255.0;
    return vec4<f32>(i, i, i, f32(alpha) / 255.0);
}

// The tile pair and fraction for this sample's own texel footprint, following
// `targets/raw_triangle/lod.rs`. The footprint is one host pixel, so a higher
// density picks a sharper level.
struct HostLod {
    tile0: u32,
    tile1: u32,
    fraction: f32,
}

fn host_lod(flags: u32, footprint: f32) -> HostLod {
    let base = framebuffer_color_snapshot[1];
    let max_level = framebuffer_color_snapshot[2];
    let detail = select(0u, 1u, (flags & HOST_DETAIL) != 0u);
    var lod: HostLod;
    if footprint < 1.0 {
        lod.tile0 = base;
        lod.tile1 = base + detail;
        lod.fraction = max(host_float(3u), footprint);
    } else {
        let level = u32(floor(log2(footprint)));
        if level >= max_level {
            lod.tile0 = base + max_level + detail;
            lod.tile1 = lod.tile0;
            lod.fraction = 1.0;
        } else {
            lod.tile0 = base + level + detail;
            lod.tile1 = lod.tile0 + 1u;
            lod.fraction = footprint / f32(1u << level) - 1.0;
        }
    }
    if (flags & HOST_LOD_TILES) == 0u {
        lod.tile0 = base;
        lod.tile1 = base + 1u;
    }
    return lod;
}

// The RDP's noise source has no public definition; this one only has to be
// uncorrelated across guest-sized cells and independent of density.
fn host_noise(position: vec2<f32>) -> f32 {
    let cell = vec2<u32>(position / host_float(4u));
    var h = cell.x * 0x9e3779b1u ^ cell.y * 0x85ebca77u;
    h = (h ^ (h >> 15u)) * 0xc2b2ae3du;
    return f32((h >> 24u) & 0xffu) / 255.0;
}

struct HostColor {
    rgb: vec3<f32>,
    memory: f32,
}

fn host_blend_color(selector: u32, incoming: HostColor) -> HostColor {
    switch selector {
        case 1u: { return HostColor(vec3<f32>(0.0), 1.0); }
        case 2u: { return HostColor(fragment_blend_params.blend_color.rgb, 0.0); }
        case 3u: { return HostColor(fragment_blend_params.fog_color.rgb, 0.0); }
        default: { return incoming; }
    }
}

fn host_blend_cycle(
    p: u32,
    a: u32,
    m: u32,
    b: u32,
    incoming: HostColor,
    alpha: f32,
    shade_alpha: f32,
    full_precision: bool,
) -> HostColor {
    var weight_a = 0.0;
    switch a {
        case 0u: { weight_a = alpha; }
        case 1u: { weight_a = fragment_blend_params.fog_color.a; }
        case 2u: { weight_a = shade_alpha; }
        default: {}
    }
    if full_precision {
        // 32-bit color output mode keeps full floating-point blend weights so
        // skies, fog, water, and lighting gradients stay band-free.
        weight_a = clamp(weight_a, 0.0, 1.0);
    } else {
        // The blender's A input is five bits wide. Full precision would leave a
        // translucent layer visibly brighter here than in the guest image.
        let five = u32(clamp(weight_a, 0.0, 1.0) * 255.0 + 0.5) >> 3u;
        weight_a = f32((five << 3u) | (five >> 2u)) / 255.0;
    }
    var weight_b = 0.0;
    switch b {
        case 0u: { weight_b = 1.0 - weight_a; }
        // Memory alpha is stored coverage, which is full here.
        case 1u, 2u: { weight_b = 1.0; }
        default: {}
    }
    let first = host_blend_color(p, incoming);
    let second = host_blend_color(m, incoming);
    return HostColor(
        first.rgb * weight_a + second.rgb * weight_b,
        first.memory * weight_a + second.memory * weight_b,
    );
}

fn host_sample_tmem_bilinear(raw_s: i32, raw_t: i32) -> TmemSampleResult {
    var result: TmemSampleResult;
    result.color = vec4<f32>(0.0);
    if tmem_tile_binding.bound == 0u {
        result.status = TMEM_SAMPLE_STATUS_NO_TILE_BINDING;
        return result;
    }
    // Fail closed on unsupported formats matching `tmem_sample.wgsl` +
    // `host_direct_texel` coverage (YUV / unknown direct formats, non-RGBA
    // 32-bit direct tiles, and 32-bit indexed TLUT tiles).
    if tmem_tile_binding.lut_mode == TMEM_TLUT_MODE_DISABLED {
        if tmem_tile_binding.format == 1u
            || tmem_tile_binding.format > 4u
            || (tmem_tile_binding.pixel_size == TMEM_PIXEL_SIZE_BITS32
                && tmem_tile_binding.format != TMEM_IMAGE_FORMAT_RGBA)
        {
            result.status = TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT;
            return result;
        }
    } else if tmem_tile_binding.pixel_size == TMEM_PIXEL_SIZE_BITS32 {
        result.status = TMEM_SAMPLE_STATUS_UNSUPPORTED_FORMAT;
        return result;
    }
    let cell = address_texture_cell_wgsl(tmem_tile_binding, raw_s, raw_t);
    var ok00 = false;
    var ok10 = false;
    var ok01 = false;
    var ok11 = false;
    let c00 = tmem_sample_texel(tmem_tile_binding, cell.s0, cell.t0, &ok00);
    let c10 = tmem_sample_texel(tmem_tile_binding, cell.s1, cell.t0, &ok10);
    let c01 = tmem_sample_texel(tmem_tile_binding, cell.s0, cell.t1, &ok01);
    let c11 = tmem_sample_texel(tmem_tile_binding, cell.s1, cell.t1, &ok11);
    let sf = i32(cell.sf);
    let tf = i32(cell.tf);
    let w00 = (TEXEL_FRACTION_SCALE - sf) * (TEXEL_FRACTION_SCALE - tf);
    let w10 = sf * (TEXEL_FRACTION_SCALE - tf);
    let w01 = (TEXEL_FRACTION_SCALE - sf) * tf;
    let w11 = sf * tf;
    if (!ok00 && w00 != 0)
        || (!ok10 && w10 != 0)
        || (!ok01 && w01 != 0)
        || (!ok11 && w11 != 0)
    {
        result.status = TMEM_SAMPLE_STATUS_INVALID_BYTE;
        return result;
    }
    let fx = f32(cell.sf) / f32(TEXEL_FRACTION_SCALE);
    let fy = f32(cell.tf) / f32(TEXEL_FRACTION_SCALE);
    let top = mix(c00, c10, fx);
    let bot = mix(c01, c11, fx);
    result.color = mix(top, bot, fy);
    result.status = TMEM_SAMPLE_STATUS_OK;
    return result;
}

fn host_sample_tmem_single(coord: vec2<f32>, is_point: bool, filter_mode: u32) -> TmemSampleResult {
    let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));
    if filter_mode == HOST_TEX_FILTER_NEAREST {
        return sample_committed_rgba16_point_bound(raw.x, raw.y);
    }
    if filter_mode == HOST_TEX_FILTER_BILINEAR {
        return host_sample_tmem_bilinear(raw.x, raw.y);
    }
    if is_point {
        return sample_committed_rgba16_point_bound(raw.x, raw.y);
    }
    return sample_committed_rgba16_three_nearest_bound(raw.x, raw.y);
}

fn host_rect_adjusted_coord(uv: vec2<f32>, duv_dx: vec2<f32>, duv_dy: vec2<f32>) -> vec2<f32> {
    var coord = uv;
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
    let has_rect_bounds = (fragment_combine_params.sampling_flags & 16u) != 0u;
    if is_rect {
        if has_rect_bounds && !is_point {
            coord -= 0.5 * (
                fragment_combine_params.rect_scale.x * duv_dx
                + fragment_combine_params.rect_scale.y * duv_dy
            );
            let wrap_s = tmem_tile_binding.mask_s != 0u && tmem_tile_binding.mode_s_clamp == 0u;
            let wrap_t = tmem_tile_binding.mask_t != 0u && tmem_tile_binding.mode_t_clamp == 0u;
            if wrap_s {
                coord.x = clamp(
                    coord.x,
                    fragment_combine_params.uv_bounds.x,
                    fragment_combine_params.uv_bounds.z,
                );
            }
            if wrap_t {
                coord.y = clamp(
                    coord.y,
                    fragment_combine_params.uv_bounds.y,
                    fragment_combine_params.uv_bounds.w,
                );
            }
        } else {
            coord -= 0.5 * (duv_dx + duv_dy);
        }
    }
    return coord;
}

// Presentation-only TMEM anisotropic + filter-mode sampler for non-rect 3D
// draws (or rect draws with explicit filter override). Averages evenly spaced
// taps along the screen-space major derivative axis whenever the footprint is
// minified and anisotropic, keeping magnified and head-on surfaces single-tap.
fn host_sample_tmem_fidelity(
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
    filter_mode: u32,
    max_aniso: u32,
) -> TmemSampleResult {
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
    let coord = host_rect_adjusted_coord(uv, duv_dx, duv_dy);
    if !is_rect && max_aniso > 1u {
        let texel_scale = sprite_scale() / f32(TEXEL_FRACTION_SCALE);
        let jx = duv_dx * texel_scale;
        let jy = duv_dy * texel_scale;
        let len_x = length(jx);
        let len_y = length(jy);
        let major_len = max(len_x, len_y);
        let minor_len = min(len_x, len_y);
        if major_len > 1.0 && major_len > minor_len * 1.25 {
            let major_duv = select(duv_dy, duv_dx, len_x >= len_y);
            let ratio = clamp(major_len / max(minor_len, 1.0e-4), 1.0, f32(max_aniso));
            let taps = clamp(u32(ceil(ratio)), 2u, max_aniso);
            var sum = vec4<f32>(0.0);
            var status = TMEM_SAMPLE_STATUS_OK;
            for (var k = 0u; k < taps; k = k + 1u) {
                let offset = (f32(k) + 0.5) / f32(taps) - 0.5;
                let tap = host_sample_tmem_single(coord + major_duv * offset, is_point, filter_mode);
                sum += tap.color;
                status = sprite_status(status, tap.status);
            }
            return TmemSampleResult(status, sum / f32(taps));
        }
    }
    return host_sample_tmem_single(coord, is_point, filter_mode);
}

fn host_texel1(
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
    filter_mode: u32,
    max_aniso: u32,
) -> TmemSampleResult {
    if filter_mode != HOST_TEX_FILTER_AUTHENTIC || max_aniso > 1u {
        return host_sample_tmem_fidelity(uv, duv_dx, duv_dy, filter_mode, max_aniso);
    }
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let coord = host_rect_adjusted_coord(uv, duv_dx, duv_dy);
    let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));
    if is_point {
        return sample_committed_rgba16_point_bound(raw.x, raw.y);
    }
    return sample_committed_rgba16_three_nearest_bound(raw.x, raw.y);
}

fn host_sample_no_sprite(
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
) -> TmemSampleResult {
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let coord = host_rect_adjusted_coord(uv, duv_dx, duv_dy);
    if hd_texture_params.enabled != 0u {
        let hd_scale = sprite_scale();
        let hd_origin = sprite_origin();
        let hd_tex_pos = (coord * hd_scale - hd_origin) / f32(TEXEL_FRACTION_SCALE);
        let hd_u = hd_axis_uv(
            hd_tex_pos.x,
            hd_texture_params.base_width,
            hd_texture_params.clamp_width,
            tmem_tile_binding.mode_s_clamp != 0u,
            tmem_tile_binding.mask_s,
            is_point,
        );
        let hd_v = hd_axis_uv(
            hd_tex_pos.y,
            hd_texture_params.base_height,
            hd_texture_params.clamp_height,
            tmem_tile_binding.mode_t_clamp != 0u,
            tmem_tile_binding.mask_t,
            is_point,
        );
        return TmemSampleResult(
            TMEM_SAMPLE_STATUS_OK,
            textureSample(hd_override_texture, hd_override_sampler, vec2<f32>(hd_u, hd_v)),
        );
    }
    let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));
    if is_point {
        return sample_committed_rgba16_point_bound(raw.x, raw.y);
    }
    return sample_committed_rgba16_three_nearest_bound(raw.x, raw.y);
}

fn host_finish_blend(
    flags: u32,
    combined: vec4<f32>,
    alpha: f32,
    coverage: f32,
    shade_alpha: f32,
) -> vec4<f32> {
    if (flags & HOST_KEEP_COLOR) != 0u {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    let full_color_precision = (flags & HOST_FULL_COLOR_PRECISION) != 0u;
    var result = HostColor(combined.rgb, 0.0);
    if (flags & HOST_COPY) == 0u {
        let blend = fragment_blend_params;
        let force = (flags & HOST_FORCE_BLEND) != 0u;
        var p = blend.cycle0_p;
        var a = blend.cycle0_a;
        var m = blend.cycle0_m;
        var b = blend.cycle0_b;
        if (flags & HOST_TWO_CYCLE) != 0u {
            result = host_blend_cycle(p, a, m, b, result, alpha, shade_alpha, full_color_precision);
            p = blend.cycle1_p;
            a = blend.cycle1_a;
            m = blend.cycle1_m;
            b = blend.cycle1_b;
        }
        if force {
            result = host_blend_cycle(p, a, m, b, result, alpha, shade_alpha, full_color_precision);
        } else {
            result = host_blend_color(p, result);
            // The VI blends a partially covered edge with its background;
            // the host image does that here instead.
            if (flags & HOST_ANTIALIAS) != 0u {
                result.rgb *= coverage;
                result.memory = mix(1.0, result.memory, coverage);
            }
        }
    }
    return vec4<f32>(
        clamp(result.rgb, vec3<f32>(0.0), vec3<f32>(1.0)),
        clamp(result.memory, 0.0, 1.0),
    );
}

fn host_eval_combiner(
    position: vec4<f32>,
    flags: u32,
    texel0: vec4<f32>,
    texel1: vec4<f32>,
    lod_fraction: f32,
    color: vec4<f32>,
) -> vec4<f32> {
    if (flags & HOST_COPY) != 0u {
        if (flags & HOST_PACKED_FILL) != 0u {
            // Centroid UV derivatives can cross a column at a clipped MSAA edge.
            let column = u32(position.x) / u32(host_float(4u));
            return select(fragment_material_params.prim_color, fragment_material_params.env_color, (column & 1u) != 0u);
        }
        return texel0;
    }
    var inputs: CombinerInputs;
    inputs.tex_val0 = texel0;
    inputs.tex_val1 = texel1;
    inputs.prim_color = fragment_material_params.prim_color;
    inputs.shade_color = color;
    inputs.env_color = fragment_material_params.env_color;
    inputs.key_center = vec3<f32>(host_float(8u), host_float(9u), host_float(10u));
    inputs.key_scale = vec3<f32>(host_float(11u), host_float(12u), host_float(13u));
    inputs.lod_fraction = lod_fraction;
    inputs.prim_lod_frac = fragment_material_params.prim_lod_frac;
    inputs.noise = host_noise(position.xy);
    inputs.k4 = host_float(6u);
    inputs.k5 = host_float(7u);
    let params = CombineParams(fragment_combine_params.low, fragment_combine_params.high);
    if (flags & HOST_TWO_CYCLE) != 0u {
        return run_two_cycle(params, inputs).combiner_color;
    }
    return run_one_cycle(params, inputs).combiner_color;
}

fn host_eval_lod(
    flags: u32,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
    is_rect: bool,
    max_aniso: u32,
) -> HostLod {
    if (flags & (HOST_LOD | HOST_TEXEL1)) == 0u {
        return HostLod(0u, 0u, 0.0);
    }
    var footprint: f32;
    if max_aniso > 1u && !is_rect {
        let texel_scale = sprite_scale() / f32(TEXEL_FRACTION_SCALE);
        let lx = length(duv_dx * texel_scale);
        let ly = length(duv_dy * texel_scale);
        let major_len = max(lx, ly);
        let minor_len = min(lx, ly);
        footprint = max(minor_len, major_len / f32(max_aniso));
    } else {
        let step = max(abs(duv_dx), abs(duv_dy));
        footprint = max(step.x, step.y) / f32(TEXEL_FRACTION_SCALE);
    }
    return host_lod(flags, footprint);
}

fn host_rect_adjusted_coord_tile(
    tile: TileBindingParams,
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
) -> vec2<f32> {
    var coord = uv;
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
    let has_rect_bounds = (fragment_combine_params.sampling_flags & 16u) != 0u;
    if is_rect {
        if has_rect_bounds && !is_point {
            coord -= 0.5 * (
                fragment_combine_params.rect_scale.x * duv_dx
                + fragment_combine_params.rect_scale.y * duv_dy
            );
            let wrap_s = tile.mask_s != 0u && tile.mode_s_clamp == 0u;
            let wrap_t = tile.mask_t != 0u && tile.mode_t_clamp == 0u;
            if wrap_s {
                coord.x = clamp(
                    coord.x,
                    fragment_combine_params.uv_bounds.x,
                    fragment_combine_params.uv_bounds.z,
                );
            }
            if wrap_t {
                coord.y = clamp(
                    coord.y,
                    fragment_combine_params.uv_bounds.y,
                    fragment_combine_params.uv_bounds.w,
                );
            }
        } else {
            coord -= 0.5 * (duv_dx + duv_dy);
        }
    }
    return coord;
}

fn host_sample_point_tile(tile: TileBindingParams, raw_s: i32, raw_t: i32) -> vec4<f32> {
    let clamp_s = tile.mask_s == 0u || tile.mode_s_clamp != 0u;
    let clamp_t = tile.mask_t == 0u || tile.mode_t_clamp != 0u;
    var base_s = 0i;
    var frac_s = 0u;
    relative_axis_coordinate(
        raw_s,
        tile.shift_s,
        tile.low_s,
        tile.high_s,
        clamp_s,
        &base_s,
        &frac_s,
    );
    var base_t = 0i;
    var frac_t = 0u;
    relative_axis_coordinate(
        raw_t,
        tile.shift_t,
        tile.low_t,
        tile.high_t,
        clamp_t,
        &base_t,
        &frac_t,
    );
    let column = address_axis_texel(
        base_s,
        tile.low_s,
        tile.high_s,
        tile.mode_s_mirror != 0u,
        tile.mode_s_clamp != 0u,
        tile.mask_s,
    );
    var row = address_axis_texel(
        base_t,
        tile.low_t,
        tile.high_t,
        tile.mode_t_mirror != 0u,
        tile.mode_t_clamp != 0u,
        tile.mask_t,
    );
    if clamp_t && (tile.high_t >> 2u) < (tile.low_t >> 2u) {
        row &= 255u;
    }
    var ok = false;
    return tmem_sample_texel(tile, column, row, &ok);
}

// Single-tile uniform-only sampler: reads `host_base_tile` directly from
// constant memory without copying into `var<private> tmem_tile_binding`, and
// links zero LOD, TEXEL1, anisotropy, or sprite-filter code.
fn host_sample_single_tile_uniform(
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
) -> vec4<f32> {
    let tile = host_base_tile;
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let coord = host_rect_adjusted_coord_tile(tile, uv, duv_dx, duv_dy);
    if hd_texture_params.enabled != 0u {
        let hd_scale = vec2<f32>(
            sprite_axis_scale(tile.shift_s),
            sprite_axis_scale(tile.shift_t),
        );
        let hd_origin = vec2<f32>(
            f32(i32(tile.low_s) * TILE_TO_TEXEL_FRACTION_SCALE),
            f32(i32(tile.low_t) * TILE_TO_TEXEL_FRACTION_SCALE),
        );
        let hd_tex_pos = (coord * hd_scale - hd_origin) / f32(TEXEL_FRACTION_SCALE);
        let hd_u = hd_axis_uv(
            hd_tex_pos.x,
            hd_texture_params.base_width,
            hd_texture_params.clamp_width,
            tile.mode_s_clamp != 0u,
            tile.mask_s,
            is_point,
        );
        let hd_v = hd_axis_uv(
            hd_tex_pos.y,
            hd_texture_params.base_height,
            hd_texture_params.clamp_height,
            tile.mode_t_clamp != 0u,
            tile.mask_t,
            is_point,
        );
        return textureSample(hd_override_texture, hd_override_sampler, vec2<f32>(hd_u, hd_v));
    }
    let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));
    if is_point {
        return host_sample_point_tile(tile, raw.x, raw.y);
    }
    return sample_committed_rgba16_three_nearest(tile, raw.x, raw.y).color;
}

// Ultra-lean no-`discard` entry point for single-tile, non-LOD, non-aniso,
// non-sprite-filter draws (the dominant case for 3D meshes and bilinear rects).
// Never touches `var<private> tmem_tile_binding`, `host_tile`, `host_lod`,
// `host_sample_tmem_fidelity`, `host_texel1`, or `sprite_*`.
@fragment
fn fs_host_color_only_single_tile_fast(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
) -> @location(0) vec4<f32> {
    let flags = framebuffer_color_snapshot[0];
    let uv = stw.xy / max(stw.z, 1.0e-30);
    let duv_dx = dpdx(uv);
    let duv_dy = dpdy(uv);
    var texel0 = vec4<f32>(0.0);
    if (flags & HOST_TEXEL0) != 0u {
        texel0 = host_sample_single_tile_uniform(uv, duv_dx, duv_dy);
    }
    let combined = host_eval_combiner(position, flags, texel0, texel0, 0.0, color);
    let alpha = select(clamp(combined.a, 0.0, 1.0), 1.0, (flags & HOST_ALPHA_IS_COVERAGE) != 0u);
    return host_finish_blend(flags, combined, alpha, 1.0, color.a);
}

// No-`discard`, no-sprite-filter color-only entry point for opaque and
// non-cutout 3D/bilinear draws using LOD, TEXEL1, or anisotropic filtering.
@fragment
fn fs_host_color_only_nodiscard_fast(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
) -> @location(0) vec4<f32> {
    let flags = framebuffer_color_snapshot[0];
    let uv = stw.xy / max(stw.z, 1.0e-30);
    let duv_dx = dpdx(uv);
    let duv_dy = dpdy(uv);
    let tex_fidelity = framebuffer_color_snapshot[14];
    let tex_filter = tex_fidelity & 3u;
    let raw_aniso = (tex_fidelity >> 2u) & 63u;
    let max_aniso = select(1u, raw_aniso, raw_aniso > 1u && tex_filter != HOST_TEX_FILTER_NEAREST);
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;

    tmem_tile_binding = host_base_tile;
    let lod = host_eval_lod(flags, duv_dx, duv_dy, is_rect, max_aniso);
    var texel0 = vec4<f32>(0.0);
    if (flags & HOST_TEXEL0) != 0u {
        if (flags & HOST_LOD_TILES) != 0u {
            tmem_tile_binding = host_tile(lod.tile0);
        }
        let use_baseline = hd_texture_params.enabled != 0u
            || (tex_filter == HOST_TEX_FILTER_AUTHENTIC && max_aniso <= 1u)
            || (is_rect && (flags & HOST_COPY) != 0u);
        if use_baseline {
            texel0 = host_sample_no_sprite(uv, duv_dx, duv_dy).color;
        } else {
            texel0 = host_sample_tmem_fidelity(uv, duv_dx, duv_dy, tex_filter, max_aniso).color;
        }
    }
    var texel1 = texel0;
    if (flags & HOST_TEXEL1) != 0u {
        tmem_tile_binding = host_tile(lod.tile1);
        texel1 = host_texel1(uv, duv_dx, duv_dy, tex_filter, max_aniso).color;
    }
    let combined = host_eval_combiner(position, flags, texel0, texel1, lod.fraction, color);
    let alpha = select(clamp(combined.a, 0.0, 1.0), 1.0, (flags & HOST_ALPHA_IS_COVERAGE) != 0u);
    return host_finish_blend(flags, combined, alpha, 1.0, color.a);
}

// Alpha-discarding color-only entry point without sprite filtering (for 3D
// alpha-cutout / CVG_X_ALPHA foliage and decals without `sprite_edge` register
// pressure).
@fragment
fn fs_host_color_only_discard_fast(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
) -> @location(0) vec4<f32> {
    let flags = framebuffer_color_snapshot[0];
    let uv = stw.xy / max(stw.z, 1.0e-30);
    let duv_dx = dpdx(uv);
    let duv_dy = dpdy(uv);
    let tex_fidelity = framebuffer_color_snapshot[14];
    let tex_filter = tex_fidelity & 3u;
    let raw_aniso = (tex_fidelity >> 2u) & 63u;
    let max_aniso = select(1u, raw_aniso, raw_aniso > 1u && tex_filter != HOST_TEX_FILTER_NEAREST);
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;

    tmem_tile_binding = host_base_tile;
    let lod = host_eval_lod(flags, duv_dx, duv_dy, is_rect, max_aniso);
    var texel0 = vec4<f32>(0.0);
    if (flags & HOST_TEXEL0) != 0u {
        if (flags & HOST_LOD_TILES) != 0u {
            tmem_tile_binding = host_tile(lod.tile0);
        }
        let use_baseline = hd_texture_params.enabled != 0u
            || (tex_filter == HOST_TEX_FILTER_AUTHENTIC && max_aniso <= 1u)
            || (is_rect && (flags & HOST_COPY) != 0u);
        if use_baseline {
            texel0 = host_sample_no_sprite(uv, duv_dx, duv_dy).color;
        } else {
            texel0 = host_sample_tmem_fidelity(uv, duv_dx, duv_dy, tex_filter, max_aniso).color;
        }
    }
    var texel1 = texel0;
    if (flags & HOST_TEXEL1) != 0u {
        tmem_tile_binding = host_tile(lod.tile1);
        texel1 = host_texel1(uv, duv_dx, duv_dy, tex_filter, max_aniso).color;
    }
    let combined = host_eval_combiner(position, flags, texel0, texel1, lod.fraction, color);
    var alpha = clamp(combined.a, 0.0, 1.0);
    if (flags & HOST_ALPHA_COMPARE) != 0u {
        var threshold = host_float(5u);
        if (flags & HOST_ALPHA_NOISE) != 0u {
            threshold = host_noise(position.xy);
        }
        if (flags & HOST_COPY) != 0u {
            threshold = 0.5;
        }
        if alpha < threshold {
            discard;
        }
    }
    var coverage = 1.0;
    if (flags & HOST_COVERAGE_TIMES_ALPHA) != 0u {
        if coverage_times_alpha_value(COVERAGE_FULL, u32(alpha * 255.0 + 0.5)) == 0u {
            discard;
        }
        coverage = alpha;
    }
    if (flags & HOST_ALPHA_IS_COVERAGE) != 0u {
        alpha = coverage;
    }
    return host_finish_blend(flags, combined, alpha, coverage, color.a);
}

// --- HOST_SPRITE_ENTRY_POINTS ---

fn fs_host_eval(
    position: vec4<f32>,
    stw: vec3<f32>,
    color: vec4<f32>,
) -> FragmentOutput {
    let flags = framebuffer_color_snapshot[0];
    let keep = (flags & HOST_KEEP_COLOR) != 0u;
    if (flags & HOST_SOLID) != 0u {
        let solid = select(vec4<f32>(fragment_material_params.prim_color.rgb, 0.0), vec4<f32>(0.0, 0.0, 0.0, 1.0), keep);
        return FragmentOutput(solid, vec4<f32>(0.0));
    }
    let uv = stw.xy / max(stw.z, 1.0e-30);
    let duv_dx = dpdx(uv);
    let duv_dy = dpdy(uv);
    let tex_fidelity = framebuffer_color_snapshot[14];
    let tex_filter = tex_fidelity & 3u;
    let raw_aniso = (tex_fidelity >> 2u) & 63u;
    let max_aniso = select(1u, raw_aniso, raw_aniso > 1u && tex_filter != HOST_TEX_FILTER_NEAREST);
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
    let sprite_filter = (fragment_combine_params.sampling_flags >> 2u) & 3u;

    tmem_tile_binding = host_base_tile;
    let lod = host_eval_lod(flags, duv_dx, duv_dy, is_rect, max_aniso);
    var status = TMEM_SAMPLE_STATUS_OK;
    var texel0 = vec4<f32>(0.0);
    if (flags & HOST_TEXEL0) != 0u {
        if (flags & HOST_LOD_TILES) != 0u {
            tmem_tile_binding = host_tile(lod.tile0);
        }
        let use_baseline = hd_texture_params.enabled != 0u
            || (tex_filter == HOST_TEX_FILTER_AUTHENTIC && max_aniso <= 1u)
            || (is_rect && ((flags & HOST_COPY) != 0u || (is_point && sprite_filter != 0u)));
        var sampled: TmemSampleResult;
        if use_baseline {
            sampled = host_sample(uv, color);
        } else {
            sampled = host_sample_tmem_fidelity(uv, duv_dx, duv_dy, tex_filter, max_aniso);
        }
        texel0 = sampled.color;
        status = sampled.status;
    }
    var texel1 = texel0;
    if (flags & HOST_TEXEL1) != 0u {
        tmem_tile_binding = host_tile(lod.tile1);
        let sampled = host_texel1(uv, duv_dx, duv_dy, tex_filter, max_aniso);
        texel1 = sampled.color;
        status = sprite_status(status, sampled.status);
    }
    if status != TMEM_SAMPLE_STATUS_OK {
        return FragmentOutput(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec4<f32>(f32(status) / 255.0, 0.0, 0.0, 0.0));
    }

    let combined = host_eval_combiner(position, flags, texel0, texel1, lod.fraction, color);
    var alpha = clamp(combined.a, 0.0, 1.0);
    if (flags & HOST_ALPHA_COMPARE) != 0u {
        var threshold = host_float(5u);
        if (flags & HOST_ALPHA_NOISE) != 0u {
            threshold = host_noise(position.xy);
        }
        // A copied RGBA16 texel passes on its one alpha bit.
        if (flags & HOST_COPY) != 0u {
            threshold = 0.5;
        }
        if alpha < threshold {
            discard;
        }
    }
    var coverage = 1.0;
    if (flags & HOST_COVERAGE_TIMES_ALPHA) != 0u {
        if coverage_times_alpha_value(COVERAGE_FULL, u32(alpha * 255.0 + 0.5)) == 0u {
            discard;
        }
        coverage = alpha;
    }
    if (flags & HOST_ALPHA_IS_COVERAGE) != 0u {
        alpha = coverage;
    }
    return FragmentOutput(
        host_finish_blend(flags, combined, alpha, coverage, color.a),
        vec4<f32>(0.0),
    );
}

@fragment
fn fs_host(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
) -> FragmentOutput {
    return fs_host_eval(position, stw, color);
}

// Single-target entry point used when `HostReplay::needs_status_check()` proves
// no reachable tile can emit a non-OK TMEM status. Dropping the unused 4x MSAA
// `R8Unorm` status attachment keeps 4x MSAA tile memory at 32 bytes/pixel
// (Rgba8Unorm x4 + Depth32Float x4) on Apple Silicon TBDR.
@fragment
fn fs_host_color_only(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
) -> @location(0) vec4<f32> {
    return fs_host_eval(position, stw, color).color;
}

// No-`discard` color-only entry point with sprite filtering (EdgeSmooth / Smooth
// / Smart2d) for opaque point-sampled sprites and COPY rects, enabling hardware
// HSR + Early-Z on Apple Silicon TBDR.
@fragment
fn fs_host_color_only_nodiscard_sprite(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
) -> @location(0) vec4<f32> {
    let flags = framebuffer_color_snapshot[0];
    let uv = stw.xy / max(stw.z, 1.0e-30);
    let duv_dx = dpdx(uv);
    let duv_dy = dpdy(uv);
    let tex_fidelity = framebuffer_color_snapshot[14];
    let tex_filter = tex_fidelity & 3u;
    let raw_aniso = (tex_fidelity >> 2u) & 63u;
    let max_aniso = select(1u, raw_aniso, raw_aniso > 1u && tex_filter != HOST_TEX_FILTER_NEAREST);
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
    let sprite_filter = (fragment_combine_params.sampling_flags >> 2u) & 3u;

    tmem_tile_binding = host_base_tile;
    let lod = host_eval_lod(flags, duv_dx, duv_dy, is_rect, max_aniso);
    var texel0 = vec4<f32>(0.0);
    if (flags & HOST_TEXEL0) != 0u {
        if (flags & HOST_LOD_TILES) != 0u {
            tmem_tile_binding = host_tile(lod.tile0);
        }
        let use_baseline = hd_texture_params.enabled != 0u
            || (tex_filter == HOST_TEX_FILTER_AUTHENTIC && max_aniso <= 1u)
            || (is_rect && ((flags & HOST_COPY) != 0u || (is_point && sprite_filter != 0u)));
        if use_baseline {
            texel0 = host_sample(uv, color).color;
        } else {
            texel0 = host_sample_tmem_fidelity(uv, duv_dx, duv_dy, tex_filter, max_aniso).color;
        }
    }
    var texel1 = texel0;
    if (flags & HOST_TEXEL1) != 0u {
        tmem_tile_binding = host_tile(lod.tile1);
        texel1 = host_texel1(uv, duv_dx, duv_dy, tex_filter, max_aniso).color;
    }
    let combined = host_eval_combiner(position, flags, texel0, texel1, lod.fraction, color);
    let alpha = select(clamp(combined.a, 0.0, 1.0), 1.0, (flags & HOST_ALPHA_IS_COVERAGE) != 0u);
    return host_finish_blend(flags, combined, alpha, 1.0, color.a);
}
