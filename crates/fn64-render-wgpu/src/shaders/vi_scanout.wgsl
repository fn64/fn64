// Zero-readback GPU VI scanout compute passes (bit-exact port of vi_scanout.rs).
//
// Stages:
// 1. decode_rgba8_texture / decode_packed_rdram -> plane_a (RGBA8 u32) + cov_buf (u32 in 1..=8)
// 2. filter_dither_and_aa -> plane_a -> plane_b (dither restore for cov==8, silhouette AA for cov<8)
// 3. filter_divot -> plane_b -> plane_a (horizontal 3-tap median when any neighbor cov != 8)
// 4. resample_to_texture / resample_to_buffer -> separable U2.10 bilinear or replicate + sqrt gamma + gamma dither

struct ViScanoutUniforms {
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
    // Packed flags:
    // bit 0: format (0 = Rgba16, 1 = Rgba32)
    // bit 1: dither_restore
    // bit 2: silhouette_aa
    // bit 3: silhouette_interlaced
    // bit 4: divot
    // bit 5: bilinear
    // bit 6: gamma
    // bit 7: gamma_dither
    // bit 8: deblur
    // bit 9: has_external_coverage
    flags: u32,
    // Byte offset into `src_rdram` for `decode_packed_rdram`; linear pixel
    // offset into `rdp_color_cov` for `decode_rdp_color_cov`.
    origin_offset_units: u32,
    x_offset_u2_10: u32,
    x_step_u2_10: u32,
    y_offset_u2_10: u32,
    y_step_u2_10: u32,
    noise_seed_lo: u32,
    noise_seed_hi: u32,
}

const FLAG_FORMAT_RGBA32: u32 = 1u << 0u;
const FLAG_DITHER_RESTORE: u32 = 1u << 1u;
const FLAG_SILHOUETTE_AA: u32 = 1u << 2u;
const FLAG_SILHOUETTE_INTERLACED: u32 = 1u << 3u;
const FLAG_DIVOT: u32 = 1u << 4u;
const FLAG_BILINEAR: u32 = 1u << 5u;
const FLAG_GAMMA: u32 = 1u << 6u;
const FLAG_GAMMA_DITHER: u32 = 1u << 7u;
const FLAG_DEBLUR: u32 = 1u << 8u;
const FLAG_HAS_EXTERNAL_COV: u32 = 1u << 9u;

const SCALE_FRACTION_BITS: u32 = 10u;
const SCALE_ONE: u32 = 1024u;
const SCALE_HALF: u32 = 512u;
const SCALE_FRAC_MASK: u32 = 1023u;

@group(0) @binding(0)
var<uniform> u: ViScanoutUniforms;

// Decode bindings (group 1)
@group(1) @binding(0)
var<storage, read> src_rdram: array<u32>;
@group(1) @binding(1)
var<storage, read> src_ext_cov: array<u32>;
@group(1) @binding(2)
var<storage, read_write> decode_plane: array<u32>;
@group(1) @binding(3)
var<storage, read_write> decode_cov: array<u32>;

// Texture decode binding (group 1, distinct binding index for naga validity)
@group(1) @binding(4)
var src_rgba8_tex: texture_2d<f32>;

// Filter / Resample bindings (group 1)
@group(1) @binding(5)
var<storage, read> filter_src: array<u32>;
@group(1) @binding(6)
var<storage, read> filter_cov: array<u32>;
@group(1) @binding(7)
var<storage, read_write> filter_dst: array<u32>;

// Resample-to-texture output binding (group 1)
@group(1) @binding(8)
var dst_rgba8_tex: texture_storage_2d<rgba8unorm, write>;

fn pack_rgba(r: u32, g: u32, b: u32, a: u32) -> u32 {
    return (r & 0xffu) | ((g & 0xffu) << 8u) | ((b & 0xffu) << 16u) | ((a & 0xffu) << 24u);
}

fn unpack_r(p: u32) -> u32 { return p & 0xffu; }
fn unpack_g(p: u32) -> u32 { return (p >> 8u) & 0xffu; }
fn unpack_b(p: u32) -> u32 { return (p >> 16u) & 0xffu; }
fn unpack_a(p: u32) -> u32 { return (p >> 24u) & 0xffu; }

fn expand_five_bit(v: u32) -> u32 {
    return ((v & 0x1fu) << 3u) | ((v & 0x1fu) >> 2u);
}

@compute @workgroup_size(8, 8, 1)
fn decode_packed_rdram(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.src_width || gid.y >= u.src_height {
        return;
    }
    let idx = gid.y * u.src_width + gid.x;
    if (u.flags & FLAG_FORMAT_RGBA32) != 0u {
        let logical = u.origin_offset_units + idx * 4u;
        let word = src_rdram[logical >> 2u];
        // Native-word-swizzled RDRAM (^3 byte lane mapping)
        let r = (word >> 24u) & 0xffu;
        let g = (word >> 16u) & 0xffu;
        let b = (word >> 8u) & 0xffu;
        let alpha_cov = word & 0xffu;
        let alpha5 = alpha_cov & 0x1fu;
        let a = expand_five_bit(alpha5);
        let cov = ((alpha_cov >> 5u) & 7u) + 1u;
        decode_plane[idx] = pack_rgba(r, g, b, a);
        decode_cov[idx] = cov;
    } else {
        let logical = u.origin_offset_units + idx * 2u;
        let word = src_rdram[logical >> 2u];
        // Native-word-swizzled RDRAM (^2 halfword lane mapping)
        let shift = select(16u, 0u, (logical & 2u) != 0u);
        let pixel16 = (word >> shift) & 0xffffu;
        let r = expand_five_bit((pixel16 >> 11u) & 0x1fu);
        let g = expand_five_bit((pixel16 >> 6u) & 0x1fu);
        let b = expand_five_bit((pixel16 >> 1u) & 0x1fu);
        var cov: u32;
        if (u.flags & FLAG_HAS_EXTERNAL_COV) != 0u {
            cov = src_ext_cov[idx];
        } else {
            let low_bit = pixel16 & 1u;
            let stored = (low_bit << 2u) | select(0u, 3u, low_bit != 0u);
            cov = (stored & 7u) + 1u;
        }
        decode_plane[idx] = pack_rgba(r, g, b, 255u);
        decode_cov[idx] = cov;
    }
}

@compute @workgroup_size(8, 8, 1)
fn decode_rdp_color_cov(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.src_width || gid.y >= u.src_height {
        return;
    }
    let idx = gid.y * u.src_width + gid.x;
    let buf_idx = u.origin_offset_units + idx;
    let word = src_rdram[buf_idx];
    if (u.flags & FLAG_FORMAT_RGBA32) != 0u {
        let r = (word >> 24u) & 0xffu;
        let g = (word >> 16u) & 0xffu;
        let b = (word >> 8u) & 0xffu;
        let alpha_cov = word & 0xffu;
        let alpha5 = alpha_cov & 0x1fu;
        let a = expand_five_bit(alpha5);
        let cov = ((alpha_cov >> 5u) & 7u) + 1u;
        decode_plane[idx] = pack_rgba(r, g, b, a);
        decode_cov[idx] = cov;
    } else {
        let pixel16 = word & 0xffffu;
        let r = expand_five_bit((pixel16 >> 11u) & 0x1fu);
        let g = expand_five_bit((pixel16 >> 6u) & 0x1fu);
        let b = expand_five_bit((pixel16 >> 1u) & 0x1fu);
        let cov = (word >> 16u) & 0xfu;
        decode_plane[idx] = pack_rgba(r, g, b, 255u);
        decode_cov[idx] = cov;
    }
}

@compute @workgroup_size(8, 8, 1)
fn decode_rgba8_texture(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.src_width || gid.y >= u.src_height {
        return;
    }
    let idx = gid.y * u.src_width + gid.x;
    let texel = textureLoad(src_rgba8_tex, vec2<i32>(i32(gid.x), i32(gid.y)), 0);
    let r = u32(clamp(round(texel.r * 255.0), 0.0, 255.0));
    let g = u32(clamp(round(texel.g * 255.0), 0.0, 255.0));
    let b = u32(clamp(round(texel.b * 255.0), 0.0, 255.0));
    let a = u32(clamp(round(texel.a * 255.0), 0.0, 255.0));
    decode_plane[idx] = pack_rgba(r, g, b, a);
    decode_cov[idx] = 8u;
}

@compute @workgroup_size(8, 8, 1)
fn filter_dither_and_aa(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.src_width || gid.y >= u.src_height {
        return;
    }
    let x = i32(gid.x);
    let y = i32(gid.y);
    let w = i32(u.src_width);
    let h = i32(u.src_height);
    let idx = gid.y * u.src_width + gid.x;
    let orig = filter_src[idx];
    let cov = filter_cov[idx];

    if (u.flags & FLAG_DEBLUR) != 0u {
        filter_dst[idx] = orig;
        return;
    }

    let dither_on = (u.flags & FLAG_DITHER_RESTORE) != 0u;
    let aa_on = (u.flags & FLAG_SILHOUETTE_AA) != 0u;

    if dither_on && cov == 8u {
        let cr = unpack_r(orig) >> 3u;
        let cg = unpack_g(orig) >> 3u;
        let cb = unpack_b(orig) >> 3u;
        var rr = i32(cr << 3u);
        var rg = i32(cg << 3u);
        var rb = i32(cb << 3u);
        let y0 = max(y - 1, 0);
        let y1 = min(y + 1, h - 1);
        let x0 = max(x - 1, 0);
        let x1 = min(x + 1, w - 1);
        for (var ny = y0; ny <= y1; ny = ny + 1) {
            for (var nx = x0; nx <= x1; nx = nx + 1) {
                if nx == x && ny == y {
                    continue;
                }
                let np = filter_src[u32(ny) * u.src_width + u32(nx)];
                let nr = unpack_r(np) >> 3u;
                let ng = unpack_g(np) >> 3u;
                let nb = unpack_b(np) >> 3u;
                rr = rr + select(0, 1, nr > cr) - select(0, 1, nr < cr);
                rg = rg + select(0, 1, ng > cg) - select(0, 1, ng < cg);
                rb = rb + select(0, 1, nb > cb) - select(0, 1, nb < cb);
            }
        }
        filter_dst[idx] = pack_rgba(u32(rr), u32(rg), u32(rb), unpack_a(orig));
        return;
    }

    if aa_on && cov < 8u {
        let dy = select(1, 2, (u.flags & FLAG_SILHOUETTE_INTERLACED) != 0u);
        var offsets = array<vec2<i32>, 6>(
            vec2<i32>(-1, -dy),
            vec2<i32>(1, -dy),
            vec2<i32>(-2, 0),
            vec2<i32>(2, 0),
            vec2<i32>(-1, dy),
            vec2<i32>(1, dy),
        );
        var count = 0u;
        var min1_r = 255u; var min2_r = 255u; var max1_r = 0u; var max2_r = 0u;
        var min1_g = 255u; var min2_g = 255u; var max1_g = 0u; var max2_g = 0u;
        var min1_b = 255u; var min2_b = 255u; var max1_b = 0u; var max2_b = 0u;
        for (var i = 0u; i < 6u; i = i + 1u) {
            let nx = x + offsets[i].x;
            let ny = y + offsets[i].y;
            if nx < 0 || ny < 0 || nx >= w || ny >= h {
                continue;
            }
            let nidx = u32(ny) * u.src_width + u32(nx);
            if filter_cov[nidx] != 8u {
                continue;
            }
            let np = filter_src[nidx];
            count = count + 1u;

            let vr = unpack_r(np);
            if vr <= min1_r { min2_r = min1_r; min1_r = vr; } else if vr < min2_r { min2_r = vr; }
            if vr >= max1_r { max2_r = max1_r; max1_r = vr; } else if vr > max2_r { max2_r = vr; }

            let vg = unpack_g(np);
            if vg <= min1_g { min2_g = min1_g; min1_g = vg; } else if vg < min2_g { min2_g = vg; }
            if vg >= max1_g { max2_g = max1_g; max1_g = vg; } else if vg > max2_g { max2_g = vg; }

            let vb = unpack_b(np);
            if vb <= min1_b { min2_b = min1_b; min1_b = vb; } else if vb < min2_b { min2_b = vb; }
            if vb >= max1_b { max2_b = max1_b; max1_b = vb; } else if vb > max2_b { max2_b = vb; }
        }
        if count >= 3u {
            let fg_w = cov;
            let bg_w = 8u - cov;

            let fgr = unpack_r(orig);
            let bgr = u32(clamp(i32(min(fgr, min2_r)) + i32(max(fgr, max2_r)) - i32(fgr), 0, 255));
            let out_r = (fg_w * fgr + bg_w * bgr + 4u) / 8u;

            let fgg = unpack_g(orig);
            let bgg = u32(clamp(i32(min(fgg, min2_g)) + i32(max(fgg, max2_g)) - i32(fgg), 0, 255));
            let out_g = (fg_w * fgg + bg_w * bgg + 4u) / 8u;

            let fgb = unpack_b(orig);
            let bgb = u32(clamp(i32(min(fgb, min2_b)) + i32(max(fgb, max2_b)) - i32(fgb), 0, 255));
            let out_b = (fg_w * fgb + bg_w * bgb + 4u) / 8u;

            filter_dst[idx] = pack_rgba(out_r, out_g, out_b, unpack_a(orig));
            return;
        }
    }

    filter_dst[idx] = orig;
}

fn median3(a: u32, b: u32, c: u32) -> u32 {
    return min(max(a, b), max(min(a, b), c));
}

@compute @workgroup_size(8, 8, 1)
fn filter_divot(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.src_width || gid.y >= u.src_height {
        return;
    }
    let idx = gid.y * u.src_width + gid.x;
    let center = filter_src[idx];
    if u.src_width < 3u || gid.x == 0u || gid.x + 1u >= u.src_width {
        filter_dst[idx] = center;
        return;
    }
    if filter_cov[idx - 1u] == 8u && filter_cov[idx] == 8u && filter_cov[idx + 1u] == 8u {
        filter_dst[idx] = center;
        return;
    }
    let left = filter_src[idx - 1u];
    let right = filter_src[idx + 1u];
    let r = median3(unpack_r(left), unpack_r(center), unpack_r(right));
    let g = median3(unpack_g(left), unpack_g(center), unpack_g(right));
    let b = median3(unpack_b(left), unpack_b(center), unpack_b(right));
    filter_dst[idx] = pack_rgba(r, g, b, unpack_a(center));
}

fn u64_add(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let lo = a.x + b.x;
    let carry = select(0u, 1u, lo < a.x);
    return vec2<u32>(lo, a.y + b.y + carry);
}

fn u64_xor(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    return vec2<u32>(a.x ^ b.x, a.y ^ b.y);
}

fn u64_shr(a: vec2<u32>, shift: u32) -> vec2<u32> {
    return vec2<u32>((a.x >> shift) | (a.y << (32u - shift)), a.y >> shift);
}

fn u64_mul(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let a0 = a.x & 0xffffu;
    let a1 = a.x >> 16u;
    let b0 = b.x & 0xffffu;
    let b1 = b.x >> 16u;
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 16u) + (p01 & 0xffffu) + (p10 & 0xffffu);
    let lo = (p00 & 0xffffu) | ((mid & 0xffffu) << 16u);
    let hi_low = p11 + (p01 >> 16u) + (p10 >> 16u) + (mid >> 16u);
    let hi = hi_low + a.x * b.y + a.y * b.x;
    return vec2<u32>(lo, hi);
}

fn reference_noise_bit_v1(seed: vec2<u32>, output_pixel: u32, channel: u32) -> u32 {
    let c1 = vec2<u32>(0x7f4a7c15u, 0x9e3779b9u);
    let c2 = vec2<u32>(0x1ce4e5b9u, 0xbf58476du);
    let c3 = vec2<u32>(0x133111ebu, 0x94d049bbu);
    let key = u64_xor(
        u64_xor(seed, u64_mul(vec2<u32>(output_pixel, 0u), c1)),
        u64_mul(vec2<u32>(channel, 0u), c2),
    );
    var mixed = u64_add(key, c1);
    mixed = u64_mul(u64_xor(mixed, u64_shr(mixed, 30u)), c2);
    mixed = u64_mul(u64_xor(mixed, u64_shr(mixed, 27u)), c3);
    mixed = u64_xor(mixed, u64_shr(mixed, 31u));
    return mixed.x & 1u;
}

fn gamma_dither_quantize(channel: u32, random_bit: u32) -> u32 {
    let q = min(channel + random_bit, 255u) >> 1u;
    return (q << 1u) | (q >> 6u);
}

fn isqrt_u32(n: u32) -> u32 {
    var r = u32(sqrt(f32(n)));
    loop {
        if (r + 1u) * (r + 1u) > n {
            break;
        }
        r = r + 1u;
    }
    loop {
        if r * r <= n {
            break;
        }
        r = r - 1u;
    }
    return r;
}

fn lerp_u2_10_ch(lo: u32, hi: u32, frac: u32) -> u32 {
    let lo_w = SCALE_ONE - frac;
    return (lo * lo_w + hi * frac + SCALE_HALF) >> SCALE_FRACTION_BITS;
}

fn lerp_u2_10_rgba(lo: u32, hi: u32, frac: u32) -> u32 {
    if frac == 0u {
        return lo;
    }
    return pack_rgba(
        lerp_u2_10_ch(unpack_r(lo), unpack_r(hi), frac),
        lerp_u2_10_ch(unpack_g(lo), unpack_g(hi), frac),
        lerp_u2_10_ch(unpack_b(lo), unpack_b(hi), frac),
        lerp_u2_10_ch(unpack_a(lo), unpack_a(hi), frac),
    );
}

struct AxisSample {
    lower: u32,
    upper: u32,
    frac: u32,
}

fn axis_sample(output_index: u32, offset_u2_10: u32, step_u2_10: u32, source_extent: u32) -> AxisSample {
    let pos = offset_u2_10 + output_index * step_u2_10;
    let integer = pos >> SCALE_FRACTION_BITS;
    let last = source_extent - 1u;
    if integer >= last {
        return AxisSample(last, last, 0u);
    }
    return AxisSample(integer, integer + 1u, pos & SCALE_FRAC_MASK);
}

fn compute_output_pixel(ox: u32, oy: u32) -> u32 {
    let sx = axis_sample(ox, u.x_offset_u2_10, u.x_step_u2_10, u.src_width);
    let sy = axis_sample(oy, u.y_offset_u2_10, u.y_step_u2_10, u.src_height);
    var rgba: u32;
    if (u.flags & FLAG_BILINEAR) != 0u && (u.flags & FLAG_DEBLUR) == 0u {
        let p00 = filter_src[sy.lower * u.src_width + sx.lower];
        let p01 = filter_src[sy.upper * u.src_width + sx.lower];
        let v_lo = lerp_u2_10_rgba(p00, p01, sy.frac);
        if sx.frac == 0u || sx.lower == sx.upper {
            rgba = v_lo;
        } else {
            let p10 = filter_src[sy.lower * u.src_width + sx.upper];
            let p11 = filter_src[sy.upper * u.src_width + sx.upper];
            let v_hi = lerp_u2_10_rgba(p10, p11, sy.frac);
            rgba = lerp_u2_10_rgba(v_lo, v_hi, sx.frac);
        }
    } else {
        rgba = filter_src[sy.lower * u.src_width + sx.lower];
    }

    var r = unpack_r(rgba);
    var g = unpack_g(rgba);
    var b = unpack_b(rgba);
    let a = unpack_a(rgba);

    if (u.flags & FLAG_GAMMA) != 0u {
        r = isqrt_u32(r * 255u);
        g = isqrt_u32(g * 255u);
        b = isqrt_u32(b * 255u);
    }

    if (u.flags & FLAG_GAMMA_DITHER) != 0u {
        let pixel_index = oy * u.dst_width + ox;
        let seed = vec2<u32>(u.noise_seed_lo, u.noise_seed_hi);
        r = gamma_dither_quantize(r, reference_noise_bit_v1(seed, pixel_index, 0u));
        g = gamma_dither_quantize(g, reference_noise_bit_v1(seed, pixel_index, 1u));
        b = gamma_dither_quantize(b, reference_noise_bit_v1(seed, pixel_index, 2u));
    }

    return pack_rgba(r, g, b, a);
}

@compute @workgroup_size(8, 8, 1)
fn resample_to_buffer(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.dst_width || gid.y >= u.dst_height {
        return;
    }
    let idx = gid.y * u.dst_width + gid.x;
    filter_dst[idx] = compute_output_pixel(gid.x, gid.y);
}

@compute @workgroup_size(8, 8, 1)
fn resample_to_texture(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= u.dst_width || gid.y >= u.dst_height {
        return;
    }
    let packed = compute_output_pixel(gid.x, gid.y);
    let color = vec4<f32>(
        f32(unpack_r(packed)) / 255.0,
        f32(unpack_g(packed)) / 255.0,
        f32(unpack_b(packed)) / 255.0,
        f32(unpack_a(packed)) / 255.0,
    );
    textureStore(dst_rgba8_tex, vec2<i32>(i32(gid.x), i32(gid.y)), color);
}
