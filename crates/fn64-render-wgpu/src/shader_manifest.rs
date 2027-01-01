//! WGSL sources and assembly for the renderer pipelines.

/// Exact packed-RGBA16 storage-buffer transport used to qualify the dynamic
/// target and bounded-readback substrate before compute-raster arithmetic is
/// admitted. This is repository-owned transport code, not an emulation
/// behavior claim or an RT64-derived shader component.
#[cfg(test)]
pub const COMPUTE_RASTER_RGBA16_ROUND_TRIP_WGSL: &str =
    include_str!("shaders/compute_raster_rgba16_round_trip.wgsl");
#[cfg(all(test, feature = "host-gpu-tests"))]
pub const COMPUTE_RASTER_RGBA16_ROUND_TRIP_ENTRY_POINT: &str = "round_trip_rgba16";
pub const COMPUTE_TRIANGLE_COVERAGE_WGSL: &str =
    include_str!("shaders/compute_triangle_coverage.wgsl");
#[cfg(all(test, feature = "host-gpu-tests"))]
pub const COMPUTE_TRIANGLE_COVERAGE_ENTRY_POINT: &str = "compute_triangle_coverage";
pub const COMPUTE_TRIANGLE_HOT_COLOR_ENTRY_POINT: &str = "compute_triangle_hot_color";

/// Repository-owned host-presentation compute, not an emulation behavior
/// claim: the integer port of `production/presentation_geometry/detail.rs`'s
/// CPU compose, byte-checked against it by `gpu_compose`'s host-GPU tests.
pub const PRESENTATION_DETAIL_COMPOSE_WGSL: &str =
    include_str!("shaders/presentation_detail_compose.wgsl");
pub const PRESENTATION_DETAIL_COMPOSE_ENTRY_POINT: &str = "compose_detail";
/// Repository-owned host-presentation compute, not an emulation behavior
/// claim: the integer port of `production/presentation_geometry/detail.rs`'s
/// CPU `direct_raster`, byte-checked against it by `gpu_compose`'s host-GPU
/// tests.
pub const PRESENTATION_DIRECT_COMPOSE_WGSL: &str =
    include_str!("shaders/presentation_direct_compose.wgsl");
pub const PRESENTATION_DIRECT_COMPOSE_ENTRY_POINT: &str = "compose_direct";
/// Reduces a presentation raster's per-pixel TMEM status attachment to the
/// first failing pixel, preserving the row-major CPU scan's answer.
pub const PRESENTATION_STATUS_REDUCE_WGSL: &str =
    include_str!("shaders/presentation_status_reduce.wgsl");
pub const PRESENTATION_STATUS_REDUCE_ENTRY_POINT: &str = "reduce_status";
/// Reduces a single-sample (MSAA Off) presentation raster's TMEM status
/// attachment to the first failing pixel.
pub const PRESENTATION_STATUS_REDUCE_1X_WGSL: &str =
    include_str!("shaders/presentation_status_reduce_1x.wgsl");
pub const PRESENTATION_STATUS_REDUCE_1X_ENTRY_POINT: &str = "reduce_status_1x";
/// Copies a presentation span's single-sample seed into each sample of its
/// multisampled color attachment before the first draw.
pub const PRESENTATION_MSAA_SEED_WGSL: &str = include_str!("shaders/presentation_msaa_seed.wgsl");
/// Presentation-only 120 Hz protected opaque HUD overlay composite pass:
/// copies exact current-endpoint RGBA8 bytes under the exact output-resolution
/// current HUD coverage mask after Direct compose and before post-processing.
pub const PRESENTATION_MOTION_HUD_COPY_WGSL: &str =
    include_str!("shaders/presentation_motion_hud_copy.wgsl");
pub const PRESENTATION_MOTION_HUD_COPY_ENTRY_POINT: &str = "copy_protected_hud";

/// Presentation-only composable post-processing WGSL passes. None of these
/// shaders touch guest RDRAM or simulation state.
pub const POST_VI_DEBLUR_WGSL: &str = include_str!("shaders/post_vi_deblur.wgsl");
pub const POST_DEBAND_WGSL: &str = include_str!("shaders/post_deband.wgsl");
pub const POST_FXAA_WGSL: &str = include_str!("shaders/post_fxaa.wgsl");
pub const POST_PRESENT_WGSL: &str = include_str!("shaders/post_present.wgsl");
pub const POST_REMASTER_BLOOM_WGSL: &str = include_str!("shaders/post_remaster_bloom.wgsl");
pub const POST_REMASTER_LIGHTING_WGSL: &str = include_str!("shaders/post_remaster_lighting.wgsl");
pub const POST_CRT_WGSL: &str = include_str!("shaders/post_crt.wgsl");
pub const POST_HDR_OVERLAY_WGSL: &str = include_str!("shaders/post_hdr_overlay.wgsl");

/// Zero-readback GPU VI scanout compute shader implementing the six VI stages
/// (decode, dither restore, silhouette AA, divot median, separable U2.10
/// bilinear/replicate resampling, and gamma/gamma-dither) in exact integer math.
pub const VI_SCANOUT_WGSL: &str = include_str!("shaders/vi_scanout.wgsl");

/// GPU-resident RDP tile rasterizer (`FillRectangle` + `TextureRectangle`)
/// operating on device-resident `u32`-packed color+coverage storage buffers.
pub const RDP_TILE_RASTER_WGSL: &str = include_str!("shaders/rdp_tile_raster.wgsl");

/// Assembled GPU-resident RDP tile rasterizer module sharing `COLOR_COMBINER_WGSL`
/// and `compute_tmem_sample_wgsl()` with the exact compute-triangle pipeline.
pub fn rdp_tile_raster_wgsl() -> String {
    format!(
        "{}\n{}\n{}",
        crate::combiner::COLOR_COMBINER_WGSL,
        compute_tmem_sample_wgsl(),
        RDP_TILE_RASTER_WGSL,
    )
}

/// Exact compute-raster module assembly. Compute-owned resources live in
/// bind group 1. The compute-only TMEM variant retains the proven sampler
/// arithmetic while widening group 0 into immutable per-dispatch state
/// tables. Each invocation selects its current state before calling the
/// unchanged addressing and decoding functions.
pub fn compute_triangle_color_wgsl() -> String {
    let compute_tmem = compute_tmem_sample_wgsl();
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        crate::combiner::COLOR_COMBINER_WGSL,
        compute_tmem,
        crate::alpha_compare::ALPHA_COMPARE_FRAGMENT_FN_WGSL,
        crate::coverage::COVERAGE_FRAGMENT_FN_WGSL,
        crate::blend::BLEND_FRAGMENT_FN_WGSL,
        COMPUTE_TRIANGLE_COVERAGE_WGSL,
    )
}

fn compute_tmem_sample_wgsl() -> String {
    fn replace_once(source: String, from: &str, to: &str) -> String {
        assert_eq!(
            source.matches(from).count(),
            1,
            "compute TMEM source seam {from:?} must occur exactly once"
        );
        source.replacen(from, to, 1)
    }

    let source = replace_once(
        TMEM_SAMPLE_WGSL.to_owned(),
        "@group(0) @binding(2)\nvar<storage, read> tmem_bytes: array<u32, 1024>;\n\
         @group(0) @binding(3)\nvar<storage, read> tmem_validity_words: array<u32, 128>;\n\
         @group(0) @binding(4)\nvar<uniform> tmem_tile_binding: TileBindingParams;",
        "@group(0) @binding(2)\nvar<storage, read> tmem_bytes: array<u32>;\n\
         @group(0) @binding(3)\nvar<storage, read> tmem_validity_words: array<u32>;\n\
         @group(0) @binding(4)\nvar<storage, read> tmem_tile_bindings: array<TileBindingParams>;\n\
         var<private> tmem_state_index: u32;",
    );
    let source = replace_once(
        source,
        "let word = tmem_validity_words[address / 32u];",
        "let word = tmem_validity_words[tmem_state_index * 128u + address / 32u];",
    );
    let source = replace_once(
        source,
        "let word = tmem_bytes[address / 4u];",
        "let word = tmem_bytes[tmem_state_index * 1024u + address / 4u];",
    );
    let source = replace_once(
        source,
        "return sample_committed_rgba16_three_nearest(tmem_tile_binding, raw_s, raw_t);",
        "return sample_committed_rgba16_three_nearest(\n\
             tmem_tile_bindings[tmem_state_index], raw_s, raw_t\n\
         );",
    );
    replace_once(
        source,
        "fn sample_committed_rgba16_point_bound(raw_s: i32, raw_t: i32) -> TmemSampleResult {\n    var result: TmemSampleResult;",
        "fn sample_committed_rgba16_point_bound(raw_s: i32, raw_t: i32) -> TmemSampleResult {\n    let tmem_tile_binding = tmem_tile_bindings[tmem_state_index];\n    var result: TmemSampleResult;",
    )
}

pub const TRIANGLE_PIPELINE_VERTEX_WGSL: &str =
    include_str!("shaders/triangle_pipeline_vertex.wgsl");
pub const TRIANGLE_PIPELINE_VERTEX_ENTRY_POINT: &str = "vs_main";
pub const TRIANGLE_PIPELINE_FRAGMENT_WRAPPER_WGSL: &str =
    include_str!("shaders/triangle_pipeline_fragment.wgsl");
pub const TRIANGLE_PIPELINE_FRAGMENT_ENTRY_POINT: &str = "fs_main";

/// Published committed-TMEM textured-draw card, Option B: the fragment-
/// callable WGSL port of `tmem/read.rs`+`tmem/sample.rs`'s committed
/// physical-TMEM addressing/filter chain. Library-only (no `@group`/
/// `@binding` entry point of its own besides its module-scope storage/
/// uniform bindings), concatenated into the combined fragment source ahead
/// of this file's own `@fragment` wrapper, matching `color_combiner.wgsl`'s
/// established pattern.
pub const TMEM_SAMPLE_WGSL: &str = include_str!("shaders/tmem_sample.wgsl");

/// The fragment shader module actually submitted to `wgpu`: `color_combiner.wgsl`'s
/// existing library functions (reused byte-for-byte, unmodified) concatenated
/// with `tmem_sample.wgsl`'s TMEM addressing/filter port,
/// `ALPHA_COMPARE_FRAGMENT_FN_WGSL`'s real per-fragment alpha-compare gate
/// (alpha-compare production card §3a -- reused verbatim, not re-typed
/// inline, matching this seam's own no-duplication convention),
/// `COVERAGE_FRAGMENT_FN_WGSL`'s existing, already-GPU-differentially-
/// validated `Full`/`Save` `cvg_dst` callable (production coverage node 1 --
/// reused verbatim, same no-duplication convention),
/// `blend_fragment_fn.wgsl`'s admitted-subset blend-cycle callable
/// (production blend wiring slice 1 -- same no-duplication convention), and
/// this component's thin `@fragment` wrapper. WGSL has no cross-module
/// include mechanism reachable from separate `wgpu::ShaderSource::Wgsl`
/// strings in this wgpu version, so the six source files are combined into
/// one module at this seam, not at shader-module-creation time in
/// `targets/triangle_pipeline.rs` -- keeping that file free of string
/// concatenation logic and this module the single place the combined
/// source text is assembled.
pub fn triangle_pipeline_fragment_wgsl() -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        crate::combiner::COLOR_COMBINER_WGSL,
        TMEM_SAMPLE_WGSL,
        crate::alpha_compare::ALPHA_COMPARE_FRAGMENT_FN_WGSL,
        crate::coverage::COVERAGE_FRAGMENT_FN_WGSL,
        crate::blend::BLEND_FRAGMENT_FN_WGSL,
        TRIANGLE_PIPELINE_FRAGMENT_WRAPPER_WGSL
    )
}

const PRESENTATION_HD_TEXTURE_DECLS_WGSL: &str = r#"
// Stage 6c Presentation-only HD texture replacement bindings (@group(1)).
// Present ONLY in `PresentationPipelines` (2x/4x/8x host presentation), never
// in the exact guest-RDRAM triangle or compute pipelines.
struct HdTextureParams {
    enabled: u32,
    base_width: f32,
    base_height: f32,
    clamp_width: f32,
    clamp_height: f32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(1) @binding(0)
var hd_override_texture: texture_2d<f32>;
@group(1) @binding(1)
var hd_override_sampler: sampler;
@group(1) @binding(2)
var<uniform> hd_texture_params: HdTextureParams;

fn hd_axis_uv(
    tex_pos: f32,
    base_dim: f32,
    clamp_dim: f32,
    clamp_bit: bool,
    mask: u32,
    is_point: bool,
) -> f32 {
    var pos = tex_pos;
    if !is_point {
        if mask == 0u || (clamp_bit && clamp_dim > 0.0) {
            let max_texel = max(clamp_dim - 1.0, 0.0);
            pos = clamp(pos, 0.0, max_texel);
        }
        return (pos + 0.5) / base_dim;
    }
    if mask == 0u || (clamp_bit && clamp_dim > 0.0) {
        let upper = select(clamp_dim, max(clamp_dim - 1.0e-4, 0.0), mask != 0u && clamp_dim > base_dim);
        pos = clamp(pos, 0.0, upper);
    }
    return pos / base_dim;
}

struct FragmentOutput {"#;

const PRESENTATION_HD_SAMPLE_BRANCH_WGSL: &str = r#"        if hd_texture_params.enabled != 0u {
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
            sample.color = textureSample(
                hd_override_texture,
                hd_override_sampler,
                vec2<f32>(hd_u, hd_v),
            );
            sample.status = TMEM_SAMPLE_STATUS_OK;
        } else if sprite_filter == SPRITE_FILTER_SMOOTH {"#;

const PRESENTATION_SMART_2D_WGSL: &str = include_str!("shaders/presentation_smart_2d.wgsl");

const PRESENTATION_SMART_2D_SAMPLE_BRANCH_WGSL: &str = r#"        } else if sprite_filter == SPRITE_FILTER_EDGE {
            sample = sprite_edge(texel, ramp, color);
        } else if sprite_filter == SPRITE_FILTER_SMART_2D && is_rect {
            let smart_scale = sprite_scale() / f32(TEXEL_FRACTION_SCALE);
            sample = sprite_smart_2d(
                texel,
                sprite_texel_position(uv),
                raw,
                duv_dx * smart_scale,
                duv_dy * smart_scale,
                color,
            );
        } else if is_point {"#;

/// Presentation-only triangle fragment shader: extends
/// [`triangle_pipeline_fragment_wgsl`] with `@group(1)` HD texture replacement
/// bindings and the 2D-only `Smart2d` upscaler while leaving the frozen exact
/// guest-RDRAM fragment shader source completely untouched.
pub fn presentation_triangle_fragment_wgsl() -> String {
    fn replace_once(source: String, from: &str, to: &str) -> String {
        assert_eq!(
            source.matches(from).count(),
            1,
            "presentation HD texture seam {from:?} must occur exactly once"
        );
        source.replacen(from, to, 1)
    }

    let source = replace_once(
        triangle_pipeline_fragment_wgsl(),
        "struct FragmentOutput {",
        PRESENTATION_HD_TEXTURE_DECLS_WGSL,
    );
    let source = replace_once(
        source,
        "@fragment\nfn fs_main(",
        &format!("{PRESENTATION_SMART_2D_WGSL}\n@fragment\nfn fs_main("),
    );
    let source = replace_once(
        source,
        "        if sprite_filter == SPRITE_FILTER_SMOOTH {",
        PRESENTATION_HD_SAMPLE_BRANCH_WGSL,
    );
    replace_once(
        source,
        "        } else if sprite_filter == SPRITE_FILTER_EDGE {\n            sample = sprite_edge(texel, ramp, color);\n        } else if is_point {",
        PRESENTATION_SMART_2D_SAMPLE_BRANCH_WGSL,
    )
}

pub const PRESENTATION_HOST_VERTEX_WGSL: &str =
    include_str!("shaders/presentation_host_vertex.wgsl");

const PRESENTATION_HOST_FRAGMENT_WGSL: &str =
    include_str!("shaders/presentation_host_fragment.wgsl");

const HOST_SPRITE_EDGE_FAST_WGSL: &str = r#"fn sprite_edge(p: vec2<f32>, ramp: f32, shade_color: vec4<f32>) -> TmemSampleResult {
    let e_texel = vec2<i32>(floor(p));
    let scale = sprite_scale();
    let centre = select(vec2<f32>(0.0), vec2<f32>(0.5), scale <= vec2<f32>(1.0));
    let origin = sprite_origin();
    let has_bounds = (fragment_combine_params.sampling_flags & 16u) != 0u;
    var min_texel = vec2<i32>(0);
    var max_texel = vec2<i32>(0);
    if has_bounds {
        let lo = vec2<i32>(floor(sprite_texel_position(fragment_combine_params.uv_bounds.xy)));
        let hi = vec2<i32>(floor(sprite_texel_position(fragment_combine_params.uv_bounds.zw)));
        min_texel = min(lo, hi);
        max_texel = max(lo, hi);
    }
    let f = p - floor(p);
    let t = vec2<i32>(select(1, -1, f.x < 0.5), select(1, -1, f.y < 0.5));
    let local = select(f, 1.0 - f, t > vec2<i32>(0));
    let geometric_weight = clamp((0.5 - (local.x + local.y)) / ramp + 0.5, 0.0, 1.0);
    let cutout = sprite_cutout();

    var offsets = array<vec2<i32>, 9>(
        vec2<i32>(0, 0),
        vec2<i32>(t.x, 0),
        vec2<i32>(0, t.y),
        vec2<i32>(-t.x, 0),
        vec2<i32>(0, -t.y),
        vec2<i32>(t.x, -t.y),
        vec2<i32>(-t.x, t.y),
        vec2<i32>(2 * t.x, -t.y),
        vec2<i32>(-t.x, 2 * t.y),
    );
    var e = TmemSampleResult(TMEM_SAMPLE_STATUS_OK, vec4<f32>(0.0));
    var n_h = e;
    var n_v = e;
    var ke = vec4<f32>(0.0);
    var kh = vec4<f32>(0.0);
    var kv = vec4<f32>(0.0);
    var diagonal_h = false;
    var diagonal_v = false;
    var bevel = false;

    // Uniform-guarded bound (always 9u since `sampling_flags` only uses bits
    // 0..5) keeps SPIR-V/HLSL/LLVM backends from unrolling 9 full TMEM
    // decoders + `sprite_key` evaluators while preserving early exits on
    // non-edge pixels.
    let tap_count = select(9u, 0u, fragment_combine_params.sampling_flags == 0xffffffffu);
    for (var step = 0u; step < tap_count; step = step + 1u) {
        if step == 7u && !diagonal_h {
            continue;
        }
        if step == 8u && !diagonal_v {
            break;
        }
        var texel = e_texel + offsets[step];
        if has_bounds {
            texel = clamp(texel, min_texel, max_texel);
        }
        let shifted = (vec2<f32>(texel) + centre) * f32(TEXEL_FRACTION_SCALE) + origin;
        let raw = vec2<i32>(ceil(shifted / scale));
        let tap = sample_committed_rgba16_point_bound(raw.x, raw.y);
        if step == 0u {
            e = tap;
            if e.status != TMEM_SAMPLE_STATUS_OK || geometric_weight <= 0.0 {
                return e;
            }
        } else if step == 1u {
            n_h = tap;
            if all(n_h.color == e.color) {
                break;
            }
        } else if step == 2u {
            n_v = tap;
            if all(n_v.color == e.color) {
                break;
            }
        }
        let k = sprite_key(tap.color, cutout, shade_color);
        if step == 0u {
            ke = k;
        } else if step == 1u {
            kh = k;
            if sprite_same(kh, ke) {
                break;
            }
        } else if step == 2u {
            kv = k;
            if !sprite_same(kh, kv) {
                break;
            }
        } else if step == 3u {
            if sprite_same(kh, k) {
                break;
            }
        } else if step == 4u {
            if sprite_same(kv, k) {
                break;
            }
        } else if step == 5u {
            diagonal_h = sprite_same(k, ke);
        } else if step == 6u {
            diagonal_v = sprite_same(k, ke);
            if !diagonal_h && !diagonal_v {
                break;
            }
            if diagonal_h && diagonal_v {
                bevel = true;
                break;
            }
        } else if sprite_same(k, kh) {
            bevel = true;
            break;
        }
    }
    // Rejected corner at positive geometric weight (`weight == 0.0`): preserve
    // exact center-only `sprite_add`/`sprite_finish` cutout semantics for
    // `cutout == true` while skipping combiner calls when `cutout == false`.
    if !bevel && !cutout {
        return e;
    }
    let w = select(0.0, geometric_weight, bevel);
    var blend = SpriteBlend(TMEM_SAMPLE_STATUS_OK, 0.0, 0.0, vec4<f32>(0.0), vec4<f32>(0.0));
    var taps = array<TmemSampleResult, 3>(e, n_h, n_v);
    var weights = array<f32, 3>(1.0 - w, 0.5 * w, 0.5 * w);
    let blend_count = select(1u, 3u, bevel);
    for (var i = 0u; i < blend_count; i = i + 1u) {
        sprite_add(&blend, taps[i], weights[i], cutout, shade_color);
    }
    return sprite_finish(blend, cutout);
}"#;

/// Minimal fragment shader module for `HOST_SOLID` color fills and
/// non-discarding depth-only passes. Kept in its own tiny module so Metal
/// compiles it in <1 ms with zero TMEM or combiner register overhead.
pub const PRESENTATION_HOST_SOLID_FRAGMENT_WGSL: &str = r#"struct FragmentMaterialParams {
    env_color: vec4<f32>,
    prim_color: vec4<f32>,
    prim_lod_frac: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
}

@group(0) @binding(7)
var<uniform> fragment_material_params: FragmentMaterialParams;

@fragment
fn fs_host_color_only_solid() -> @location(0) vec4<f32> {
    return vec4<f32>(fragment_material_params.prim_color.rgb, 0.0);
}
"#;

const HOST_FILTER_THREE_NEAREST_ORIG_WGSL: &str = r#"    let base_255 = base * 255.0;
    let ur_255 = upper_right * 255.0;
    let ll_255 = lower_left * 255.0;

    var out = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    for (var channel = 0u; channel < 4u; channel = channel + 1u) {
        let a = i32(base_255[channel]);
        let b = i32(ur_255[channel]);
        let c = i32(ll_255[channel]);
        let value = a * TEXEL_FRACTION_SCALE + weight_ur * (b - a) + weight_ll * (c - a);
        let rounded = clamp((value + TEXEL_FRACTION_HALF_SCALE) / TEXEL_FRACTION_SCALE, 0i, 255i);
        out[channel] = f32(rounded) / 255.0;
    }
    return out;"#;

const HOST_FILTER_THREE_NEAREST_SIMD_WGSL: &str = r#"    let a = vec4<i32>(base * 255.0);
    let b = vec4<i32>(upper_right * 255.0);
    let c = vec4<i32>(lower_left * 255.0);
    let value = a * TEXEL_FRACTION_SCALE + (b - a) * weight_ur + (c - a) * weight_ll;
    let rounded = clamp(
        (value + vec4<i32>(TEXEL_FRACTION_HALF_SCALE)) / TEXEL_FRACTION_SCALE,
        vec4<i32>(0i),
        vec4<i32>(255i),
    );
    return vec4<f32>(rounded) / 255.0;"#;

const HOST_THREE_NEAREST_ORIG_WGSL: &str = r#"    var ok_base = false;
    var ok_ur = false;
    var ok_ll = false;
    let base = tmem_sample_texel(tile, select(cell.s1, cell.s0, lower), select(cell.t1, cell.t0, lower), &ok_base);
    let upper_right = tmem_sample_texel(tile, cell.s1, cell.t0, &ok_ur);
    let lower_left = tmem_sample_texel(tile, cell.s0, cell.t1, &ok_ll);"#;

const HOST_THREE_NEAREST_LOOP_WGSL: &str = r#"    var ok_base = true;
    var ok_ur = true;
    var ok_ll = true;
    var tri_cols = array<u32, 3>(select(cell.s1, cell.s0, lower), cell.s1, cell.s0);
    var tri_rows = array<u32, 3>(select(cell.t1, cell.t0, lower), cell.t0, cell.t1);
    var tri_tex = array<vec4<f32>, 3>();
    let tri_taps = select(3u, 0u, fragment_combine_params.sampling_flags == 0xffffffffu);
    for (var ti = 0u; ti < tri_taps; ti = ti + 1u) {
        var tri_ok = false;
        tri_tex[ti] = tmem_sample_texel(tile, tri_cols[ti], tri_rows[ti], &tri_ok);
    }
    let base = tri_tex[0];
    let upper_right = tri_tex[1];
    let lower_left = tri_tex[2];"#;

const HOST_BILINEAR_ORIG_WGSL: &str = r#"    var ok00 = false;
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
    }"#;

const HOST_BILINEAR_LOOP_WGSL: &str = r#"    var bi_cols = array<u32, 4>(cell.s0, cell.s1, cell.s0, cell.s1);
    var bi_rows = array<u32, 4>(cell.t0, cell.t0, cell.t1, cell.t1);
    var bi_tex = array<vec4<f32>, 4>();
    let bi_taps = select(4u, 0u, fragment_combine_params.sampling_flags == 0xffffffffu);
    for (var bi = 0u; bi < bi_taps; bi = bi + 1u) {
        var bi_ok = false;
        bi_tex[bi] = tmem_sample_texel(tmem_tile_binding, bi_cols[bi], bi_rows[bi], &bi_ok);
    }
    let c00 = bi_tex[0];
    let c10 = bi_tex[1];
    let c01 = bi_tex[2];
    let c11 = bi_tex[3];"#;

const HOST_FIDELITY_ORIG_WGSL: &str = r#"fn host_sample_tmem_single(coord: vec2<f32>, is_point: bool, filter_mode: u32) -> TmemSampleResult {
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
}"#;

const HOST_FIDELITY_COMPACT_WGSL: &str = r#"fn host_sample_tmem_single(coord: vec2<f32>, is_point: bool, filter_mode: u32) -> TmemSampleResult {
    let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));
    if filter_mode == HOST_TEX_FILTER_NEAREST || (filter_mode != HOST_TEX_FILTER_BILINEAR && is_point) {
        return sample_committed_rgba16_point_bound(raw.x, raw.y);
    }
    if filter_mode == HOST_TEX_FILTER_BILINEAR {
        return host_sample_tmem_bilinear(raw.x, raw.y);
    }
    return sample_committed_rgba16_three_nearest_bound(raw.x, raw.y);
}"#;

const HOST_ANISO_TEXEL1_ORIG_WGSL: &str = r#"fn host_sample_tmem_fidelity(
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
}"#;

const HOST_ANISO_TEXEL1_COMPACT_WGSL: &str = r#"fn host_sample_tmem_fidelity(
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
    filter_mode: u32,
    max_aniso: u32,
) -> TmemSampleResult {
    let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
    let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
    let coord = host_rect_adjusted_coord(uv, duv_dx, duv_dy);
    var taps = 1u;
    var major_duv = vec2<f32>(0.0);
    if !is_rect && max_aniso > 1u {
        let texel_scale = sprite_scale() / f32(TEXEL_FRACTION_SCALE);
        let jx = duv_dx * texel_scale;
        let jy = duv_dy * texel_scale;
        let len_x = length(jx);
        let len_y = length(jy);
        let major_len = max(len_x, len_y);
        let minor_len = min(len_x, len_y);
        if major_len > 1.0 && major_len > minor_len * 1.25 {
            major_duv = select(duv_dy, duv_dx, len_x >= len_y);
            let ratio = clamp(major_len / max(minor_len, 1.0e-4), 1.0, f32(max_aniso));
            taps = clamp(u32(ceil(ratio)), 2u, max_aniso);
        }
    }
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

fn host_texel1(
    uv: vec2<f32>,
    duv_dx: vec2<f32>,
    duv_dy: vec2<f32>,
    filter_mode: u32,
    max_aniso: u32,
) -> TmemSampleResult {
    return host_sample_tmem_fidelity(uv, duv_dx, duv_dy, filter_mode, max_aniso);
}"#;

fn compact_host_fragment_tail(tail: &str) -> String {
    let replace_once = |source: String, from: &str, to: &str| {
        assert_eq!(
            source.matches(from).count(),
            1,
            "host replay tail seam {from:?} must occur exactly once"
        );
        source.replacen(from, to, 1)
    };
    let tail = replace_once(
        tail.to_owned(),
        HOST_BILINEAR_ORIG_WGSL,
        HOST_BILINEAR_LOOP_WGSL,
    );
    let tail = replace_once(tail, HOST_FIDELITY_ORIG_WGSL, HOST_FIDELITY_COMPACT_WGSL);
    replace_once(
        tail,
        HOST_ANISO_TEXEL1_ORIG_WGSL,
        HOST_ANISO_TEXEL1_COMPACT_WGSL,
    )
}

fn apply_host_tmem_transforms(source: String) -> String {
    let replace_once = |source: String, from: &str, to: &str| {
        assert_eq!(
            source.matches(from).count(),
            1,
            "host replay seam {from:?} must occur exactly once"
        );
        source.replacen(from, to, 1)
    };
    let source = replace_once(
        source,
        HOST_THREE_NEAREST_ORIG_WGSL,
        HOST_THREE_NEAREST_LOOP_WGSL,
    );
    let source = replace_once(
        source,
        HOST_FILTER_THREE_NEAREST_ORIG_WGSL,
        HOST_FILTER_THREE_NEAREST_SIMD_WGSL,
    );
    let source = replace_once(
        source,
        "var<uniform> tmem_tile_binding: TileBindingParams;",
        "var<uniform> host_base_tile: TileBindingParams;\n\
         var<private> tmem_tile_binding: TileBindingParams;",
    );
    // The guest-path sampler decodes RGBA16 and palettes; `host_direct_texel`
    // decodes the rest.
    let source = replace_once(
        source,
        "        if tile.format != TMEM_IMAGE_FORMAT_RGBA || tile.pixel_size != TMEM_PIXEL_SIZE_BITS16 {",
        "        if false {",
    );
    let source = replace_once(
        source,
        "    } else if tile.pixel_size == TMEM_PIXEL_SIZE_BITS32 {",
        "    } else if false {",
    );
    let source = replace_once(
        source,
        "        if tmem_tile_binding.format != TMEM_IMAGE_FORMAT_RGBA\n            \
         || tmem_tile_binding.pixel_size != TMEM_PIXEL_SIZE_BITS16 {",
        "        if false {",
    );
    let source = replace_once(
        source,
        "    } else if tmem_tile_binding.pixel_size == TMEM_PIXEL_SIZE_BITS32 {",
        "    } else if false {",
    );
    let source = replace_once(
        source,
        "    return tmem_sample_rgba16_texel(tile, column, row, out_ok);\n}",
        "    *out_ok = true;\n    return host_direct_texel(tile, column, row);\n}",
    );
    // The RDP reads whatever TMEM holds. The projection stores zero for a byte
    // no load has written, which is what the native raster reads there too.
    replace_once(
        source,
        "fn tmem_byte_valid(address: u32) -> bool {",
        "fn tmem_byte_valid(address: u32) -> bool {\n    if true { return true; }",
    )
}

/// Stripped host-resolution fragment shader for non-sprite-filtered draws
/// (3D geometry, bilinear rectangles, and single-tile draws). Omits all
/// `sprite_edge` / `sprite_smart_2d` / `sprite_bilinear` / `sprite_kept`
/// functions so Metal compiles fast pipelines with low register pressure.
pub fn host_replay_fragment_fast_wgsl() -> String {
    let replace_once = |source: String, from: &str, to: &str| {
        assert_eq!(
            source.matches(from).count(),
            1,
            "host replay fast seam {from:?} must occur exactly once"
        );
        source.replacen(from, to, 1)
    };
    let source = replace_once(
        triangle_pipeline_fragment_wgsl(),
        "struct FragmentOutput {",
        PRESENTATION_HD_TEXTURE_DECLS_WGSL,
    );
    let strip_start = source
        .find("// Continuous texel coordinate")
        .expect("sprite helper strip start seam must exist");
    let strip_end = source
        .find("fn sprite_status(a: u32, b: u32) -> u32 {")
        .expect("sprite_status seam must exist");
    let edge_start = source
        .find("fn sprite_edge(p: vec2<f32>, ramp: f32, shade_color: vec4<f32>) -> TmemSampleResult {")
        .expect("sprite_edge seam must exist");
    let main_start = source
        .find("@fragment\nfn fs_main(")
        .expect("fs_main seam must exist");
    let stripped = format!(
        "{}{}{}",
        &source[..strip_start],
        &source[strip_end..edge_start],
        &source[main_start..main_start],
    );
    let prefix = apply_host_tmem_transforms(stripped);
    let fast_tail = PRESENTATION_HOST_FRAGMENT_WGSL
        .split("// --- HOST_SPRITE_ENTRY_POINTS ---")
        .next()
        .expect("HOST_SPRITE_ENTRY_POINTS marker must exist");
    let fast_tail = compact_host_fragment_tail(fast_tail);
    format!("{prefix}\n{fast_tail}")
}

/// The host-resolution replay's fragment shader: the presentation sampling
/// path as a function, then `presentation_host_fragment.wgsl`. The tile
/// binding becomes a private variable so one draw can sample two tiles.
pub fn host_replay_fragment_wgsl() -> String {
    let source = presentation_triangle_fragment_wgsl();
    let replace_once = |source: String, from: &str, to: &str| {
        assert_eq!(
            source.matches(from).count(),
            1,
            "host replay seam {from:?} must occur exactly once"
        );
        source.replacen(from, to, 1)
    };
    // Avoid WGSL `select(...)` eagerly invoking `sprite_kept` -> `run_one_cycle`
    // on non-cutout sprite draws.
    let source = replace_once(
        source,
        "    let k = select(tap.color.a, select(0.0, 1.0, sprite_kept(tap.color, shade_color)), cutout);",
        "    var k = tap.color.a;\n    if cutout {\n        k = select(0.0, 1.0, sprite_kept(tap.color, shade_color));\n    }",
    );
    // In `fs_host`, TMEM validity is unconditionally true and every tap in
    // `sprite_edge` reads the same tile, so short-circuiting after `e`, `n_h`,
    // `n_v` avoids 6-8 TMEM decodes and combiner evaluations on >95% of pixels
    // with bit-identical output.
    let sprite_edge_start = source
        .find("fn sprite_edge(p: vec2<f32>, ramp: f32, shade_color: vec4<f32>) -> TmemSampleResult {")
        .expect("sprite_edge seam must exist");
    let sprite_edge_end = sprite_edge_start
        + source[sprite_edge_start..]
            .find("\n\n// Presentation-only")
            .or_else(|| source[sprite_edge_start..].find("\n@fragment\n"))
            .expect("sprite_edge end seam must exist");
    let source = format!(
        "{}{HOST_SPRITE_EDGE_FAST_WGSL}{}",
        &source[..sprite_edge_start],
        &source[sprite_edge_end..],
    );
    let source = apply_host_tmem_transforms(source);
    let source = replace_once(
        source,
        "@fragment\nfn fs_main(\n    @builtin(position) position: vec4<f32>,\n    \
         @location(0) uv: vec2<f32>,\n    @location(1) color: vec4<f32>,\n) -> FragmentOutput {",
        "fn host_sample(uv: vec2<f32>, color: vec4<f32>) -> TmemSampleResult {",
    );
    let entry = source
        .find("fn host_sample(")
        .expect("the entry point was just renamed");
    let end = entry
        + source[entry..]
            .find("    if sample.status != TMEM_SAMPLE_STATUS_OK {")
            .expect("the sampling path ends at its status check");
    let sampling = replace_once(
        source[..end].to_owned(),
        "    if fragment_combine_params.texture_referenced != 0u {",
        "    if true {",
    );
    // Snap tiny floating-point undershoot (e.g. -1e-5 at u=0 or 31.999998 at
    // u=32) onto the integer S10.5 boundary before flooring so adjacent
    // polygons do not wrap into the opposite tile edge or drop a texel step.
    let sampling = replace_once(
        sampling,
        "        let raw = vec2<i32>(floor(coord));",
        "        let raw = vec2<i32>(floor(coord + vec2<f32>(HOST_S10_5_SNAP_EPS)));",
    );
    let full_tail = compact_host_fragment_tail(PRESENTATION_HOST_FRAGMENT_WGSL);
    format!("{sampling}    return sample;\n}}\n\n{full_tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    // The fixture identities are the schema tag, a zero byte, the
    // big-endian source length, and the exact WGSL sent to wgpu.
    const TRIANGLE_PIPELINE_FRAGMENT_FIXTURE_SCHEMA: &str =
        "fn64.render-wgpu.triangle-pipeline-fragment-fixture.v1";
    const TRIANGLE_PIPELINE_FRAGMENT_SOURCE_SHA256: [u8; 32] = [
        0x82, 0x65, 0x99, 0x6d, 0x84, 0x9f, 0xcc, 0x37, 0xec, 0x9a, 0x19, 0x33, 0xe4, 0x49, 0xd9,
        0x18, 0xc2, 0x19, 0xc6, 0x14, 0xc4, 0x99, 0xe6, 0x60, 0x4d, 0x52, 0x7e, 0xe3, 0x5b, 0x7f,
        0x6c, 0x29,
    ];
    const TRIANGLE_PIPELINE_FRAGMENT_FIXTURE_SHA256: [u8; 32] = [
        0x53, 0xac, 0x5d, 0x35, 0xc5, 0x6d, 0x1f, 0x7e, 0x2f, 0x08, 0x66, 0xf1, 0xb4, 0x17, 0x6b,
        0x3c, 0xfb, 0x91, 0xbd, 0xa9, 0xc1, 0x94, 0xc5, 0xcc, 0x72, 0x2b, 0x53, 0xd7, 0x56, 0x71,
        0xca, 0x31,
    ];
    const TRIANGLE_PIPELINE_VERTEX_FIXTURE_SCHEMA: &str =
        "fn64.render-wgpu.triangle-pipeline-vertex-fixture.v1";
    const TRIANGLE_PIPELINE_VERTEX_SOURCE_SHA256: [u8; 32] = [
        0x21, 0x31, 0xe1, 0xe3, 0x63, 0x33, 0x9a, 0x3f, 0x43, 0xc4, 0xe3, 0x9f, 0x47, 0x9f, 0xbc,
        0x55, 0xd9, 0x2b, 0xad, 0x3d, 0x88, 0xbc, 0xd6, 0x90, 0x62, 0xdc, 0x8c, 0x19, 0x62, 0x53,
        0x33, 0x77,
    ];
    const TRIANGLE_PIPELINE_VERTEX_FIXTURE_SHA256: [u8; 32] = [
        0xdb, 0x70, 0xad, 0xe0, 0x10, 0xb3, 0x4b, 0x03, 0x53, 0xf1, 0x8f, 0xef, 0x0e, 0x88, 0x35,
        0x7f, 0xb5, 0xca, 0xe4, 0x1a, 0x70, 0x51, 0xf7, 0x8a, 0x2d, 0x5a, 0xd8, 0xce, 0x6d, 0xbf,
        0xf3, 0x35,
    ];
    const TRIANGLE_PIPELINE_FRAGMENT_SOURCE_BYTES: u32 = 118_541;

    fn source_digests(source: &str, schema: &str) -> ([u8; 32], [u8; 32]) {
        let mut fixture = Sha256::new();
        fixture.update(schema.as_bytes());
        fixture.update([0]);
        fixture.update((source.len() as u64).to_be_bytes());
        fixture.update(source.as_bytes());
        (
            Sha256::digest(source.as_bytes()).into(),
            fixture.finalize().into(),
        )
    }

    #[test]
    fn triangle_pipeline_fragment_matches_frozen_shader_source() {
        let source = triangle_pipeline_fragment_wgsl();
        let (source_sha256, fixture_sha256) =
            source_digests(&source, TRIANGLE_PIPELINE_FRAGMENT_FIXTURE_SCHEMA);
        assert_eq!(source.len() as u32, TRIANGLE_PIPELINE_FRAGMENT_SOURCE_BYTES);
        assert_eq!(source_sha256, TRIANGLE_PIPELINE_FRAGMENT_SOURCE_SHA256);
        assert_eq!(fixture_sha256, TRIANGLE_PIPELINE_FRAGMENT_FIXTURE_SHA256);
    }

    #[test]
    fn triangle_pipeline_vertex_matches_frozen_shader_source() {
        let (source_sha256, fixture_sha256) = source_digests(
            TRIANGLE_PIPELINE_VERTEX_WGSL,
            TRIANGLE_PIPELINE_VERTEX_FIXTURE_SCHEMA,
        );
        assert_eq!(source_sha256, TRIANGLE_PIPELINE_VERTEX_SOURCE_SHA256);
        assert_eq!(fixture_sha256, TRIANGLE_PIPELINE_VERTEX_FIXTURE_SHA256);
    }

    #[test]
    #[ignore]
    fn triangle_pipeline_fragment_fixture_freeze_prints_digests() {
        let source = triangle_pipeline_fragment_wgsl();
        let (source_sha256, fixture_sha256) =
            source_digests(&source, TRIANGLE_PIPELINE_FRAGMENT_FIXTURE_SCHEMA);
        println!("source_bytes: {}", source.len());
        println!("source: {source_sha256:02x?}");
        println!("fixture: {fixture_sha256:02x?}");
    }

    #[test]
    #[ignore]
    fn triangle_pipeline_vertex_fixture_freeze_prints_digests() {
        let (source_sha256, fixture_sha256) = source_digests(
            TRIANGLE_PIPELINE_VERTEX_WGSL,
            TRIANGLE_PIPELINE_VERTEX_FIXTURE_SCHEMA,
        );
        println!("source: {source_sha256:02x?}");
        println!("fixture: {fixture_sha256:02x?}");
    }
}
