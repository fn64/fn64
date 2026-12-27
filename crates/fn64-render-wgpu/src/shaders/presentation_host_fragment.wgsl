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
    var ok = false;
    return tmem_read_byte(address, &ok);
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

fn host_blend_cycle(p: u32, a: u32, m: u32, b: u32, incoming: HostColor, alpha: f32, shade_alpha: f32) -> HostColor {
    var weight_a = 0.0;
    switch a {
        case 0u: { weight_a = alpha; }
        case 1u: { weight_a = fragment_blend_params.fog_color.a; }
        case 2u: { weight_a = shade_alpha; }
        default: {}
    }
    // The blender's A input is five bits wide. Full precision would leave a
    // translucent layer visibly brighter here than in the guest image.
    let five = u32(clamp(weight_a, 0.0, 1.0) * 255.0 + 0.5) >> 3u;
    weight_a = f32((five << 3u) | (five >> 2u)) / 255.0;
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

fn host_texel1(uv: vec2<f32>, duv_dx: vec2<f32>, duv_dy: vec2<f32>) -> TmemSampleResult {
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
    let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));
    if is_point {
        return sample_committed_rgba16_point_bound(raw.x, raw.y);
    }
    return sample_committed_rgba16_three_nearest_bound(raw.x, raw.y);
}

@fragment
fn fs_host(
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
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
    tmem_tile_binding = host_base_tile;
    var lod = HostLod(0u, 0u, 0.0);
    if (flags & (HOST_LOD | HOST_TEXEL1)) != 0u {
        let step = max(abs(duv_dx), abs(duv_dy));
        lod = host_lod(flags, max(step.x, step.y) / f32(TEXEL_FRACTION_SCALE));
    }
    var status = TMEM_SAMPLE_STATUS_OK;
    var texel0 = vec4<f32>(0.0);
    if (flags & HOST_TEXEL0) != 0u {
        if (flags & HOST_LOD_TILES) != 0u {
            tmem_tile_binding = host_tile(lod.tile0);
        }
        let sampled = host_sample(uv, color);
        texel0 = sampled.color;
        status = sampled.status;
    }
    var texel1 = texel0;
    if (flags & HOST_TEXEL1) != 0u {
        tmem_tile_binding = host_tile(lod.tile1);
        let sampled = host_texel1(uv, duv_dx, duv_dy);
        texel1 = sampled.color;
        status = sprite_status(status, sampled.status);
    }
    if status != TMEM_SAMPLE_STATUS_OK {
        return FragmentOutput(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec4<f32>(f32(status) / 255.0, 0.0, 0.0, 0.0));
    }

    var combined = texel0;
    if (flags & HOST_COPY) == 0u {
        var inputs: CombinerInputs;
        inputs.tex_val0 = texel0;
        inputs.tex_val1 = texel1;
        inputs.prim_color = fragment_material_params.prim_color;
        inputs.shade_color = color;
        inputs.env_color = fragment_material_params.env_color;
        inputs.key_center = vec3<f32>(host_float(8u), host_float(9u), host_float(10u));
        inputs.key_scale = vec3<f32>(host_float(11u), host_float(12u), host_float(13u));
        inputs.lod_fraction = lod.fraction;
        inputs.prim_lod_frac = fragment_material_params.prim_lod_frac;
        inputs.noise = host_noise(position.xy);
        inputs.k4 = host_float(6u);
        inputs.k5 = host_float(7u);
        let params = CombineParams(fragment_combine_params.low, fragment_combine_params.high);
        if (flags & HOST_TWO_CYCLE) != 0u {
            combined = run_two_cycle(params, inputs).combiner_color;
        } else {
            combined = run_one_cycle(params, inputs).combiner_color;
        }
    }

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
    if keep {
        return FragmentOutput(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec4<f32>(0.0));
    }

    var result = HostColor(combined.rgb, 0.0);
    if (flags & HOST_COPY) == 0u {
        let blend = fragment_blend_params;
        let force = (flags & HOST_FORCE_BLEND) != 0u;
        var p = blend.cycle0_p;
        var a = blend.cycle0_a;
        var m = blend.cycle0_m;
        var b = blend.cycle0_b;
        if (flags & HOST_TWO_CYCLE) != 0u {
            result = host_blend_cycle(p, a, m, b, result, alpha, color.a);
            p = blend.cycle1_p;
            a = blend.cycle1_a;
            m = blend.cycle1_m;
            b = blend.cycle1_b;
        }
        if force {
            result = host_blend_cycle(p, a, m, b, result, alpha, color.a);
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
    return FragmentOutput(
        vec4<f32>(clamp(result.rgb, vec3<f32>(0.0), vec3<f32>(1.0)), clamp(result.memory, 0.0, 1.0)),
        vec4<f32>(0.0),
    );
}
