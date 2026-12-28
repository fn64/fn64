// Presentation-only 2D-only edge-aware pixel-art upscaling (`Smart2d`,
// `sampling_flags` bits 2..4 == 3, `is_rect` bit 1 set).
//
// Injected exclusively into `presentation_triangle_fragment_wgsl` (and thus
// `host_replay_fragment_wgsl`), leaving the frozen exact guest-RDRAM shader
// (`triangle_pipeline_fragment_wgsl`) byte-for-byte untouched.
//
// Uses perceptual YCbCr+alpha directional edge-energy analysis over the active
// quadrant's 12-texel lattice (45-degree, 2:1 shallow, and 1:2 steep analytic AA
// bevels with 90-degree convex/concave corner preservation and checkerboard /
// thin-stroke safety). Every tap routes through `sprite_tap` so `RECT_UV_BOUNDS`
// clamps neighbor reads to the rectangle's sampled texel span (preventing tile
// and multi-strip seams), and any non-`TMEM_SAMPLE_STATUS_OK` status fails
// closed without blending invalid texels.

const SPRITE_FILTER_SMART_2D: u32 = 3u;

fn smart2d_dist(a: vec4<f32>, b: vec4<f32>) -> f32 {
    let d = a.rgb - b.rgb;
    let y = abs(0.299 * d.r + 0.587 * d.g + 0.114 * d.b);
    let u = abs(-0.169 * d.r - 0.331 * d.g + 0.500 * d.b);
    let v = abs(0.500 * d.r - 0.419 * d.g - 0.081 * d.b);
    let da = abs(a.a - b.a);
    return 48.0 * y + 7.0 * u + 6.0 * v + 48.0 * da;
}

fn sprite_smart_2d(
    texel_coord: vec2<f32>,
    texel_center: vec2<f32>,
    raw_coord: vec2<i32>,
    dpdx_p: vec2<f32>,
    dpdy_p: vec2<f32>,
    shade_color: vec4<f32>,
) -> TmemSampleResult {
    // Engage only under magnification (2x/4x+); 1x and minified draws return
    // the exact `coord`-registered point sample (`Off` parity).
    let px_w = max(max(length(dpdx_p), length(dpdy_p)), 1.0e-4);
    if px_w >= 0.75 {
        return sample_committed_rgba16_point_bound(raw_coord.x, raw_coord.y);
    }

    let e_texel = vec2<i32>(floor(texel_coord));
    let e = sprite_tap(e_texel);
    if e.status != TMEM_SAMPLE_STATUS_OK {
        return TmemSampleResult(e.status, vec4<f32>(0.0));
    }

    // Keep `e_texel` registered to `coord` (`Off`) while using the host-pixel
    // center fraction clamped to [0, 1) so 2x/4x quadrants remain symmetric.
    let f = clamp(
        texel_center - vec2<f32>(e_texel),
        vec2<f32>(0.0),
        vec2<f32>(0.999999),
    );
    let sx = select(1, -1, f.x < 0.5);
    let sy = select(1, -1, f.y < 0.5);
    let u = select(1.0 - f.x, f.x, f.x < 0.5);
    let v = select(1.0 - f.y, f.y, f.y < 0.5);
    // Corner-centered quadrant coordinates: (0, 0) = center, (0.5, 0.5) = corner.
    let qx = 0.5 - u;
    let qy = 0.5 - v;

    // Analytic signed distances (in texels) to the 45-degree, 2:1 shallow, and
    // 1:2 steep bevel lines. Short-circuit before neighbor taps when this
    // subpixel lies strictly inside the unaffected center.
    let d45 = (qx + qy - 0.5) * 0.70710678;
    let d_shallow = (0.5 * qx + qy - 0.4375) * 0.89442719;
    let d_steep = (qx + 0.5 * qy - 0.4375) * 0.89442719;
    if max(d45, max(d_shallow, d_steep)) + 0.5 * px_w <= 0.0 {
        return e;
    }

    let n_f = sprite_tap(e_texel + vec2<i32>(sx, 0));
    let n_h = sprite_tap(e_texel + vec2<i32>(0, sy));
    let n_i = sprite_tap(e_texel + vec2<i32>(sx, sy));
    let n_d = sprite_tap(e_texel + vec2<i32>(-sx, 0));
    let n_b = sprite_tap(e_texel + vec2<i32>(0, -sy));
    let n_c = sprite_tap(e_texel + vec2<i32>(sx, -sy));
    let n_g = sprite_tap(e_texel + vec2<i32>(-sx, sy));
    let n_f4 = sprite_tap(e_texel + vec2<i32>(2 * sx, 0));
    let n_i4 = sprite_tap(e_texel + vec2<i32>(2 * sx, sy));
    let n_h5 = sprite_tap(e_texel + vec2<i32>(0, 2 * sy));
    let n_i5 = sprite_tap(e_texel + vec2<i32>(sx, 2 * sy));

    let tap_status = sprite_status(
        sprite_status(
            sprite_status(sprite_status(e.status, n_f.status), sprite_status(n_h.status, n_i.status)),
            sprite_status(sprite_status(n_d.status, n_b.status), sprite_status(n_c.status, n_g.status)),
        ),
        sprite_status(
            sprite_status(n_f4.status, n_i4.status),
            sprite_status(n_h5.status, n_i5.status),
        ),
    );
    if tap_status != TMEM_SAMPLE_STATUS_OK {
        return TmemSampleResult(tap_status, vec4<f32>(0.0));
    }

    let cutout = sprite_cutout();
    let ke = sprite_key(e.color, cutout, shade_color);
    let kf = sprite_key(n_f.color, cutout, shade_color);
    let kh = sprite_key(n_h.color, cutout, shade_color);
    let ki = sprite_key(n_i.color, cutout, shade_color);
    let kd = sprite_key(n_d.color, cutout, shade_color);
    let kb = sprite_key(n_b.color, cutout, shade_color);
    let kc = sprite_key(n_c.color, cutout, shade_color);
    let kg = sprite_key(n_g.color, cutout, shade_color);
    let kf4 = sprite_key(n_f4.color, cutout, shade_color);
    let ki4 = sprite_key(n_i4.color, cutout, shade_color);
    let kh5 = sprite_key(n_h5.color, cutout, shade_color);
    let ki5 = sprite_key(n_i5.color, cutout, shade_color);

    let d_ef = smart2d_dist(ke, kf);
    let d_eh = smart2d_dist(ke, kh);
    let edge_strength = min(d_ef, d_eh);
    if edge_strength < 1.0 {
        return e;
    }

    // Corner neighbors must share a surface across the edge (avoid 3-color smear).
    let d_fh = smart2d_dist(kf, kh);
    if d_fh > 0.5 * edge_strength {
        return e;
    }

    // Preserve convex and concave 90-degree corners: at least one perpendicular
    // diagonal neighbor (C or G) must continue E's surface.
    let c_is_e = smart2d_dist(ke, kc) < smart2d_dist(kh, kc);
    let g_is_e = smart2d_dist(ke, kg) < smart2d_dist(kf, kg);
    if !c_is_e && !g_is_e {
        return e;
    }

    let w_cut = smart2d_dist(ke, kc)
        + smart2d_dist(ke, kg)
        + smart2d_dist(ki, kh5)
        + smart2d_dist(ki, kf4)
        + 4.0 * d_fh;
    let w_keep = smart2d_dist(kh, kd)
        + smart2d_dist(kh, ki5)
        + smart2d_dist(kf, kb)
        + smart2d_dist(kf, ki4)
        + 4.0 * smart2d_dist(ke, ki);
    if w_cut >= w_keep {
        return e;
    }

    let fg = smart2d_dist(kf, kg);
    let hc = smart2d_dist(kh, kc);
    let is_shallow = (2.0 * fg <= hc) && c_is_e && !g_is_e;
    let is_steep = (2.0 * hc <= fg) && g_is_e && !c_is_e;
    let signed_dist = select(select(d45, d_steep, is_steep), d_shallow, is_shallow);
    let weight = clamp(signed_dist / px_w + 0.5, 0.0, 1.0);
    if weight <= 0.0 {
        return e;
    }

    var blend = SpriteBlend(TMEM_SAMPLE_STATUS_OK, 0.0, 0.0, vec4<f32>(0.0), vec4<f32>(0.0));
    sprite_add(&blend, e, 1.0 - weight, cutout, shade_color);
    sprite_add(&blend, n_f, 0.5 * weight, cutout, shade_color);
    sprite_add(&blend, n_h, 0.5 * weight, cutout, shade_color);
    var result = sprite_finish(blend, cutout);
    result.status = tap_status;
    return result;
}
