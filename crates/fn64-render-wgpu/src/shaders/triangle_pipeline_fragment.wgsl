// Real @fragment entry point for the triangle-pipeline slice (port card §3
// step 3, restriction set). Thin wrapper over `crate::combiner`'s existing
// WGSL transcription (`shaders/color_combiner.wgsl`, `run_one_cycle`) --
// that file defines only library functions (no `@group`/`@binding`, no
// entry point), so this wrapper is concatenated after it at the Rust build
// seam (`TRIANGLE_PIPELINE_FRAGMENT_WGSL`) into one shader module, not
// included via a WGSL-native import mechanism (none exists in this wgpu
// version). `color_combiner.wgsl`'s own source is reused byte-for-byte,
// unmodified. `tmem_sample.wgsl` (published committed-TMEM textured-draw
// card, Option B) is concatenated the same way, ahead of this file, so
// `fs_main` can call its `sample_committed_rgba16_three_nearest_bound` entry
// directly.
//
// Implements exactly RasterPS.hlsl lines 165-184 (port card §1c/§3 step 3)
// plus this slice's own texture-sample wiring: build `ColorCombiner::Inputs`
// from the vertex's interpolated color, the real per-fragment
// `tmem_sample.wgsl` texel sample, and a caller-supplied fixed
// `CombineParams`, call the one-cycle formula. Every other RasterPS block
// (alpha compare, blend, coverage, decal, depth clip) is out of scope per
// the restriction set in §3 -- this slice is opaque-only, no-blend
// (`blend: None` in the pipeline's `ColorTargetState`, not fragment-shader
// logic), smooth-shaded only (`oSmoothColor`, matching `raster_vs.wgsl`'s
// existing output naming).
//
// Observable shader failure status (card audit repair: "observable shader
// failure status"). `fs_main` writes a second color attachment
// (`@location(1)`, `Rgba8Unorm`) carrying `tmem_sample.wgsl`'s own
// `TMEM_SAMPLE_STATUS_*` code for this fragment, alongside the ordinary
// RGBA8 color attachment -- the only channel a fragment shader has to report
// a per-pixel typed failure back to the CPU. `production.rs`'s draw path
// reads this second attachment back and turns any non-`TMEM_SAMPLE_STATUS_OK`
// texel into a named `WgpuRawDpcExecutionError` variant; it is never
// silently ignored.
//
// Conditional TMEM sample call (SHADE-only-triangle repair): `fs_main` only
// calls `sample_committed_rgba16_three_nearest_bound` when
// `texture_referenced != 0` -- host-serialized from
// `CombineParams::references_texels_in_first_cycle()`, a selector-reference
// predicate over this triangle's own real `SetCombine` value (see that
// function's doc for its one narrow exception: slot C is `(A-B)*C`'s own
// coefficient, so it only counts as a reference when A and B decode to
// different selectors -- otherwise `(A-B)` is exactly zero and C's value
// can never reach the output regardless of what it decodes to). A triangle
// whose combine formula never reads TEXEL0/TEXEL1/TEXEL0_ALPHA/TEXEL1_ALPHA
// with a nonzero coefficient (e.g. a pure SHADE passthrough) legitimately
// carries `TileBindingParams::unbound()` -- calling the sampler
// unconditionally for such a triangle would report
// `TMEM_SAMPLE_STATUS_NO_TILE_BINDING` and abort the draw even though the
// combiner output never depends on the texel value. When the gate is
// closed, `tex_val0`/`tex_val1` are the fixed zero color and the reported
// status is `TMEM_SAMPLE_STATUS_OK` -- unbound must not read as success
// when the combiner *does* reference a texel, which is exactly what the
// `texture_referenced != 0` branch below still guards against: that path
// always calls the real sampler and propagates whatever status it returns,
// loud failures included.

struct FragmentCombineParams {
    low: u32,
    high: u32,
    texture_referenced: u32,
    sampling_flags: u32,
    // Presentation-only UV clamp bounds (min_u, min_v, max_u, max_v) in raw
    // S10.5 units when `sampling_flags` bit 4 (`RECT_UV_BOUNDS`) is set.
    uv_bounds: vec4<f32>,
    // Attachment-to-guest scale for centering bilinear `G_TEXRECT`s on guest
    // pixel centers at 2x/4x/8x.
    rect_scale: vec2<f32>,
    _pad0: f32,
    _pad1: f32,
}

@group(0) @binding(1)
var<uniform> fragment_combine_params: FragmentCombineParams;

// Alpha-compare production card §3b: the real post-combiner discard gate's
// mode/threshold uniform. `mode` is `OtherMode::alpha_compare()`'s wire
// encoding, guaranteed 0 (None) or 1 (Threshold) by CPU-side retrieval-time
// rejection of Reserved/Dither (see `raw_dpc::triangle_draw_data`'s and
// `production.rs`'s `PlanCollector`'s own retrieval-time panics) --
// `alpha_compare_fragment_fn` is never called with `mode == 3u` (Dither) in
// this slice. `threshold_alpha` is `G_SETBLENDCOLOR.a`, zero-extended.
struct FragmentAlphaCompareParams {
    mode: u32,
    threshold_alpha: u32,
    _reserved_0: u32,
    _reserved_1: u32,
}

@group(0) @binding(5)
var<uniform> fragment_alpha_compare_params: FragmentAlphaCompareParams;

// Production coverage node 1: the real per-fragment `cvg_dst`/coverage-alpha
// uniform, all six already-decoded `OtherMode` fields
// (`coverage_destination`/`image_read_enabled`/`force_blend`/
// `antialias_enabled`/`coverage_times_alpha`/`alpha_coverage_select`), one
// value each, host-serialized `u32`s (bool fields 0/1) matching this file's
// existing `FragmentAlphaCompareParams` convention.
//
// `coverage_destination == CVG_DST_SAVE` (3) reaching this uniform at all is
// a host-side bug the CPU caller must reject before submission (see
// `triangle_pipeline.rs`'s `fragment_coverage_params_bytes` loud panic).
// `image_read_enabled` MAY now arrive nonzero, but only under the
// `memory`-independence predicate that same function enforces
// (`!alpha_coverage_select && force_blend`, proven there against this file's
// own two coverage-output routes): `memory_count` below stays the `0u`
// literal, and under that predicate neither `output.color.a` nor
// `blend_enabled` is a function of it. No real memory coverage is supplied
// and none is invented -- the accumulation's `memory`-dependent terms
// (`destination`, `adjusted_coverage`, `wraps`) are computed and discarded.
// `fs_main` below does not re-check either condition, it trusts the
// contract this uniform's producer already enforced.
struct FragmentCoverageParams {
    coverage_destination: u32,
    image_read_enabled: u32,
    force_blend: u32,
    antialias_enabled: u32,
    coverage_times_alpha: u32,
    alpha_coverage_select: u32,
    _reserved_0: u32,
    _reserved_1: u32,
}

@group(0) @binding(6)
var<uniform> fragment_coverage_params: FragmentCoverageParams;

// Production literal combiner Slice B: the real per-triangle PRIMITIVE/
// ENVIRONMENT/PRIM_LOD_FRAC combiner-input uniform, sourced from
// `combiner_inputs_from_fragment_registers`'s already-tested normalization
// (`combiner.rs`) via `SetEnvColor`/`SetPrimColor` command-time capture
// (`RetrievedTriangleDraw.env_color`/`.prim_color`, Slice A). Absent
// SetEnvColor/SetPrimColor before the triangle, the host serializes this
// uniform as all-zero, matching `CombinerInputs`'s pre-Slice-B hardcoded
// default exactly.
struct FragmentMaterialParams {
    env_color: vec4<f32>,       // offset 0,  size 16
    prim_color: vec4<f32>,      // offset 16, size 16
    prim_lod_frac: f32,         // offset 32, size 4
    _reserved_0: f32,           // offset 36, size 4
    _reserved_1: f32,           // offset 40, size 4
    _reserved_2: f32,           // offset 44, size 4
}                                // total: 48 bytes (16-byte aligned)

@group(0) @binding(7)
var<uniform> fragment_material_params: FragmentMaterialParams;

// Resolved blend-cycle uniform. `cycle_count` is
// `crate::blend::BlendModeState::cycle_count()` (0=Copy/Fill bypass,
// 1=OneCycle, 2=TwoCycle); `cycleN_p/a/m/b` are
// `crate::blend::ResolvedBlendCycle`'s four selectors, wire-numbered exactly
// as `shaders/blend_fragment_fn.wgsl`'s header documents. `blend_color`/
// `fog_color` are `G_SETBLENDCOLOR`/`G_SETFOGCOLOR`, normalized `[0,1]`
// (`Color4::normalized()`, matching `fragment_material_params`'s own
// env/prim normalization). Host-side construction rejects, before this
// uniform is ever populated, any admitted triangle whose active cycle
// selectors require a framebuffer-*alpha* sample
// (`ResolvedBlendCycle::requires_framebuffer_alpha`) -- this uniform's
// `cycleN_b` fields are therefore never `BLEND_B_FRAMEBUFFER_ALPHA` for an
// active cycle in this pipeline today (see `production.rs`'s
// `WgpuRawDpcExecutionError::BlendRequiresFramebuffer`). `cycleN_p`/
// `cycleN_m` MAY be `BLEND_COLOR_FRAMEBUFFER` -- that is exactly what
// `has_framebuffer_color`/binding 9 below exist to serve (framebuffer-blend
// Slice B).
//
// `has_framebuffer_color` (was `_reserved_0`): `0`/`1`, `true` when this
// fixture's active cycle(s) select `BlendColorInput::Framebuffer` on `P` or
// `M` -- computed host-side in `production.rs`, matching
// `ResolvedFragmentBlendParams::reads_framebuffer_color`.
// `row_stride_words` (was `_reserved_1`): the exact `u32` word stride of
// `framebuffer_color_snapshot` below (`padded_bytes_per_row / 4`, never
// `extent.width` -- see "Row stride correctness" in the port card). WGSL
// struct layout is unaffected by this rename -- still 80 bytes, still four
// `u32` words after `cycle1_b`.
struct FragmentBlendParams {
    cycle_count: u32,
    cycle0_p: u32,
    cycle0_a: u32,
    cycle0_m: u32,
    cycle0_b: u32,
    cycle1_p: u32,
    cycle1_a: u32,
    cycle1_m: u32,
    cycle1_b: u32,
    has_framebuffer_color: u32,
    row_stride_words: u32,
    _reserved_2: u32,
    blend_color: vec4<f32>,
    fog_color: vec4<f32>,
}

@group(0) @binding(8)
var<uniform> fragment_blend_params: FragmentBlendParams;

// Framebuffer-blend Slice B: this draw's destination-color snapshot, a
// `copy_texture_to_buffer` capture of the color attachment taken before this
// draw's own pass opened, padded-row-stride-packed RGBA8 words (see
// `fragment_blend_params.row_stride_words` above). Read-only storage,
// matching this crate's TMEM storage-buffer convention (bindings 2/3).
// Fixtures whose `has_framebuffer_color` is `0u` are still bound to SOME
// buffer here (a shared host-side dummy) but never index into it.
@group(0) @binding(9)
var<storage, read> framebuffer_color_snapshot: array<u32>;

struct FragmentOutput {
    @location(0) color: vec4<f32>,
    @location(1) tmem_sample_status: vec4<f32>,
}

// This draw's alpha-compare gate: the single call site of
// `alpha_compare_fragment_fn`, shared by `fs_main`'s discard and the sprite
// filters' cutout classification. `noise_byte` is always `0u` (mode is
// guaranteed 0 or 1 by CPU-side rejection, see `FragmentAlphaCompareParams`);
// `copy_cycle_rgba16` is always `0u` (no copy-cycle triangle path exists in
// this pipeline yet).
fn alpha_compare_passes(alpha_u32: u32) -> bool {
    return alpha_compare_fragment_fn(
        fragment_alpha_compare_params.mode,
        alpha_u32,
        fragment_alpha_compare_params.threshold_alpha,
        0u,
        0u,
    );
}

// Presentation sprite filter, `sampling_flags` bits 2..4. The host sets it
// only on point-sampled draws in the host-resolution presentation raster;
// guest and single-sample draws always carry 0 and point-sample.
const SPRITE_FILTER_SMOOTH: u32 = 1u;
const SPRITE_FILTER_EDGE: u32 = 2u;

// The filters work in tile texel space: S/T after the tile's `G_SETTILE`
// shift and origin, as `relative_axis_coordinate` addresses them. A shifted
// tile (WM2000's ATTITUDE text draws two texel rows per guest line) would
// otherwise put neighbouring taps a fraction of a texel apart.
fn sprite_axis_scale(shift: u32) -> f32 {
    if shift == 0u {
        return 1.0;
    }
    if shift <= 10u {
        return 1.0 / f32(1u << shift);
    }
    return f32(1u << (16u - shift));
}

fn sprite_scale() -> vec2<f32> {
    return vec2<f32>(
        sprite_axis_scale(tmem_tile_binding.shift_s),
        sprite_axis_scale(tmem_tile_binding.shift_t),
    );
}

fn sprite_origin() -> vec2<f32> {
    return vec2<f32>(
        f32(i32(tmem_tile_binding.low_s) * TILE_TO_TEXEL_FRACTION_SCALE),
        f32(i32(tmem_tile_binding.low_t) * TILE_TO_TEXEL_FRACTION_SCALE),
    );
}

// Continuous texel coordinate of a raw S10.5 S/T aligned to the point
// sampler's quantized boundary (`ceil(origin / scale) * scale`) while
// `sprite_tap` retains the hardware origin for tap addressing.
fn sprite_texel_position(coord: vec2<f32>) -> vec2<f32> {
    let scale = sprite_scale();
    let grid_origin = ceil(sprite_origin() / scale) * scale;
    return (coord * scale - grid_origin) / f32(TEXEL_FRACTION_SCALE);
}

// The raw S/T whose shifted value is the smallest that lands in `texel`
// (plus half a texel when the shift loses no resolution), so the point
// sampler reads exactly `texel`. For `G_TEXRECT`s with presentation UV bounds,
// clamps neighbor taps to the rectangle's sampled texel span so filters never
// bleed adjacent atlas sprites or wrap across non-clamped tile seams.
fn sprite_tap(texel_in: vec2<i32>) -> TmemSampleResult {
    var texel = texel_in;
    if (fragment_combine_params.sampling_flags & 16u) != 0u {
        let min_texel = vec2<i32>(floor(sprite_texel_position(fragment_combine_params.uv_bounds.xy)));
        let max_texel = vec2<i32>(floor(sprite_texel_position(fragment_combine_params.uv_bounds.zw)));
        texel = clamp(texel, min(min_texel, max_texel), max(min_texel, max_texel));
    }
    let scale = sprite_scale();
    let centre = select(vec2<f32>(0.0), vec2<f32>(0.5), scale <= vec2<f32>(1.0));
    let shifted = (vec2<f32>(texel) + centre) * f32(TEXEL_FRACTION_SCALE) + sprite_origin();
    let raw = vec2<i32>(ceil(shifted / scale));
    return sample_committed_rgba16_point_bound(raw.x, raw.y);
}

// Whether the draw uses post-combiner alpha as a cutout: zero CVG_X_ALPHA
// coverage or the alpha-compare threshold discards the fragment.
fn sprite_cutout() -> bool {
    return fragment_coverage_params.coverage_times_alpha != 0u
        || fragment_alpha_compare_params.mode != 0u;
}

// Evaluate the same post-combiner discard rule `fs_main` applies on one
// sampled texel, so draws whose combiner alpha comes from `prim`/`shade`
// never misclassify a colored alpha-0 texel as invisible black.
fn sprite_kept(texel_color: vec4<f32>, shade_color: vec4<f32>) -> bool {
    var tap_inputs: CombinerInputs;
    tap_inputs.tex_val0 = texel_color;
    tap_inputs.tex_val1 = texel_color;
    tap_inputs.prim_color = fragment_material_params.prim_color;
    tap_inputs.shade_color = shade_color;
    tap_inputs.env_color = fragment_material_params.env_color;
    tap_inputs.key_center = vec3<f32>(0.0, 0.0, 0.0);
    tap_inputs.key_scale = vec3<f32>(0.0, 0.0, 0.0);
    tap_inputs.lod_fraction = 0.0;
    tap_inputs.prim_lod_frac = fragment_material_params.prim_lod_frac;
    tap_inputs.noise = 0.0;
    tap_inputs.k4 = 0.0;
    tap_inputs.k5 = 0.0;
    let params = CombineParams(fragment_combine_params.low, fragment_combine_params.high);
    let combined = run_one_cycle(params, tap_inputs).combiner_color;
    let alpha_u32 = u32(clamp(combined.a, 0.0, 1.0) * 255.0 + 0.5);
    let passed = alpha_compare_passes(alpha_u32);
    let zero_cvg = fragment_coverage_params.coverage_times_alpha != 0u
        && coverage_times_alpha_value(COVERAGE_FULL, alpha_u32) == 0u;
    return passed && !zero_cvg;
}

// A weighted texel blend that never lets transparent texels' RGB (often
// black) bleed into visible ones.
struct SpriteBlend {
    status: u32,
    weight: f32,
    kept: f32,
    color: vec4<f32>,
    kept_color: vec4<f32>,
}

fn sprite_add(
    blend: ptr<function, SpriteBlend>,
    tap: TmemSampleResult,
    w: f32,
    cutout: bool,
    shade_color: vec4<f32>,
) {
    if (*blend).status == TMEM_SAMPLE_STATUS_OK {
        (*blend).status = tap.status;
    }
    let k = select(tap.color.a, select(0.0, 1.0, sprite_kept(tap.color, shade_color)), cutout);
    (*blend).weight += w;
    (*blend).kept += w * k;
    (*blend).color += w * tap.color;
    (*blend).kept_color += (w * k) * tap.color;
}

fn sprite_finish(blend: SpriteBlend, cutout: bool) -> TmemSampleResult {
    var result: TmemSampleResult;
    result.status = blend.status;
    let plain = blend.color / max(blend.weight, 1.0e-6);
    if blend.kept <= 0.0 {
        result.color = select(plain, vec4<f32>(0.0), cutout);
    } else if cutout {
        let visible = blend.kept >= 0.5 * blend.weight;
        result.color = select(vec4<f32>(0.0), blend.kept_color / blend.kept, visible);
    } else {
        result.color = vec4<f32>(blend.kept_color.rgb / blend.kept, plain.a);
    }
    return result;
}

// `p` is the texel position of exactly the S/T the point sample floors (a
// rectangle's leading pixel corner, a triangle's pixel centre), so texel
// centres sit at `n + 0.5` and the filtered image stays registered with the
// point-sampled one. Zero-weight taps are skipped so unloaded neighbor rows
// at exact texel centers never raise spurious TMEM status errors.
fn sprite_bilinear(p: vec2<f32>, shade_color: vec4<f32>) -> TmemSampleResult {
    let t = p - 0.5;
    let base = vec2<i32>(floor(t));
    let f = t - floor(t);
    let cutout = sprite_cutout();
    var blend = SpriteBlend(TMEM_SAMPLE_STATUS_OK, 0.0, 0.0, vec4<f32>(0.0), vec4<f32>(0.0));
    let w00 = (1.0 - f.x) * (1.0 - f.y);
    let w10 = f.x * (1.0 - f.y);
    let w01 = (1.0 - f.x) * f.y;
    let w11 = f.x * f.y;
    if w00 > 0.0 {
        sprite_add(&blend, sprite_tap(base), w00, cutout, shade_color);
    }
    if w10 > 0.0 {
        sprite_add(&blend, sprite_tap(base + vec2<i32>(1, 0)), w10, cutout, shade_color);
    }
    if w01 > 0.0 {
        sprite_add(&blend, sprite_tap(base + vec2<i32>(0, 1)), w01, cutout, shade_color);
    }
    if w11 > 0.0 {
        sprite_add(&blend, sprite_tap(base + vec2<i32>(1, 1)), w11, cutout, shade_color);
    }
    return sprite_finish(blend, cutout);
}

// What the edge rule compares: invisible texels are all equal whatever
// RGB they carry.
fn sprite_key(color: vec4<f32>, cutout: bool, shade_color: vec4<f32>) -> vec4<f32> {
    if cutout {
        return select(vec4<f32>(0.0), color, sprite_kept(color, shade_color));
    }
    return vec4<f32>(color.rgb * color.a, color.a);
}

fn sprite_same(a: vec4<f32>, b: vec4<f32>) -> bool {
    let d = abs(a - b);
    return max(max(d.r, d.g), max(d.b, d.a)) < (1.0 / 64.0);
}

fn sprite_status(a: u32, b: u32) -> u32 {
    return select(a, b, a == TMEM_SAMPLE_STATUS_OK);
}

// Edge-directed corner rounding (the Scale2x/EPX corner rule with an
// analytic diagonal instead of a 2x grid). Short-circuits before reading
// neighbor texels whenever the sub-texel position lies outside the corner
// bevel ramp so unloaded adjacent TMEM rows cannot refuse valid centers.
fn sprite_edge(p: vec2<f32>, ramp: f32, shade_color: vec4<f32>) -> TmemSampleResult {
    let e_texel = vec2<i32>(floor(p));
    let f = p - floor(p);
    let t = vec2<i32>(select(1, -1, f.x < 0.5), select(1, -1, f.y < 0.5));
    let local = select(f, 1.0 - f, t > vec2<i32>(0));
    let geometric_weight = clamp((0.5 - (local.x + local.y)) / ramp + 0.5, 0.0, 1.0);
    let e = sprite_tap(e_texel);
    if geometric_weight <= 0.0 {
        return e;
    }
    let n_h = sprite_tap(e_texel + vec2<i32>(t.x, 0));
    let n_v = sprite_tap(e_texel + vec2<i32>(0, t.y));
    let o_h = sprite_tap(e_texel - vec2<i32>(t.x, 0));
    let o_v = sprite_tap(e_texel - vec2<i32>(0, t.y));
    let d_h = sprite_tap(e_texel + vec2<i32>(t.x, -t.y));
    let d_v = sprite_tap(e_texel + vec2<i32>(-t.x, t.y));
    let s_h = sprite_tap(e_texel + vec2<i32>(2 * t.x, -t.y));
    let s_v = sprite_tap(e_texel + vec2<i32>(-t.x, 2 * t.y));
    let cutout = sprite_cutout();
    let ke = sprite_key(e.color, cutout, shade_color);
    let kh = sprite_key(n_h.color, cutout, shade_color);
    let kv = sprite_key(n_v.color, cutout, shade_color);
    let diagonal_h = sprite_same(sprite_key(d_h.color, cutout, shade_color), ke);
    let diagonal_v = sprite_same(sprite_key(d_v.color, cutout, shade_color), ke);
    let staircase = (diagonal_h && diagonal_v)
        || (diagonal_h && sprite_same(sprite_key(s_h.color, cutout, shade_color), kh))
        || (diagonal_v && sprite_same(sprite_key(s_v.color, cutout, shade_color), kh));
    var weight = 0.0;
    if sprite_same(kh, kv)
        && !sprite_same(kh, ke)
        && !sprite_same(kh, sprite_key(o_h.color, cutout, shade_color))
        && !sprite_same(kv, sprite_key(o_v.color, cutout, shade_color))
        && staircase {
        weight = geometric_weight;
    }
    var blend = SpriteBlend(TMEM_SAMPLE_STATUS_OK, 0.0, 0.0, vec4<f32>(0.0), vec4<f32>(0.0));
    sprite_add(&blend, e, 1.0 - weight, cutout, shade_color);
    sprite_add(&blend, n_h, 0.5 * weight, cutout, shade_color);
    sprite_add(&blend, n_v, 0.5 * weight, cutout, shade_color);
    var result = sprite_finish(blend, cutout);
    result.status = sprite_status(
        sprite_status(sprite_status(e.status, n_h.status), sprite_status(n_v.status, o_h.status)),
        sprite_status(
            sprite_status(o_v.status, sprite_status(d_h.status, d_v.status)),
            sprite_status(s_h.status, s_v.status),
        ),
    );
    return result;
}

@fragment
fn fs_main(
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
) -> FragmentOutput {
    // `uv` carries raw S10.5 texture-coordinate units (matching
    // `tmem/sample.rs`'s `TextureCoordinateS10_5`), linearly interpolated by
    // the rasterizer across the triangle -- three genuinely distinct
    // per-vertex UVs (card requirement) produce a genuinely varying `uv`
    // here, not a per-triangle constant. Interpolation can land on a
    // negative raw coordinate (raw S10.5 units are signed), so this must
    // floor toward negative infinity before truncating to `i32` -- plain
    // `i32(uv.x)` truncates toward zero and disagrees with `tmem/sample.rs`'s
    // integer-only addressing (and its own `relative_axis_coordinate` port
    // in `tmem_sample.wgsl`, which already assumes an exact integer input)
    // for any negative interpolated value.
    var sample: TmemSampleResult;
    if fragment_combine_params.texture_referenced != 0u {
        var coord = uv;
        let is_point = (fragment_combine_params.sampling_flags & 1u) != 0u;
        let is_rect = (fragment_combine_params.sampling_flags & 2u) != 0u;
        let sprite_filter = (fragment_combine_params.sampling_flags >> 2u) & 3u;
        let has_rect_bounds = (fragment_combine_params.sampling_flags & 16u) != 0u;
        // Derivatives stay in uniform control flow: every branch below depends
        // only on uniforms.
        let duv_dx = dpdx(uv);
        let duv_dy = dpdy(uv);
        if is_rect {
            if has_rect_bounds && !is_point {
                // Center bilinear texrects on guest pixel centers so 2x/4x/8x
                // stay registered with 1x and adjacent clamped strips with
                // 1-texel overlap stay seamless; clamp any wrapping axis to
                // the 1x sampled span so subpixels never wrap into texel 0.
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
                // Texrect endpoints refer to the leading pixel corner (TexrectDraw::coordinates_at).
                // Offset by a half *attachment* pixel so this also traverses new samples at 2x/4x.
                coord -= 0.5 * (duv_dx + duv_dy);
            }
        }
        let raw = vec2<i32>(floor(coord));
        let texel = sprite_texel_position(coord);
        let ramp = max(length(fwidth(texel)), 1.0e-4);
        if sprite_filter == SPRITE_FILTER_SMOOTH {
            sample = sprite_bilinear(texel, color);
        } else if sprite_filter == SPRITE_FILTER_EDGE {
            sample = sprite_edge(texel, ramp, color);
        } else if is_point {
            sample = sample_committed_rgba16_point_bound(raw.x, raw.y);
        } else {
            sample = sample_committed_rgba16_three_nearest_bound(raw.x, raw.y);
        }
    } else {
        sample.status = TMEM_SAMPLE_STATUS_OK;
        sample.color = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }

    if sample.status != TMEM_SAMPLE_STATUS_OK {
        // Report the invalid read before its undefined alpha could discard the fragment.
        return FragmentOutput(vec4<f32>(0.0), vec4<f32>(f32(sample.status) / 255.0, 0.0, 0.0, 0.0));
    }

    var inputs: CombinerInputs;
    inputs.tex_val0 = sample.color;
    inputs.tex_val1 = sample.color;
    inputs.prim_color = fragment_material_params.prim_color;
    inputs.shade_color = color;
    inputs.env_color = fragment_material_params.env_color;
    inputs.key_center = vec3<f32>(0.0, 0.0, 0.0);
    inputs.key_scale = vec3<f32>(0.0, 0.0, 0.0);
    inputs.lod_fraction = 0.0;
    inputs.prim_lod_frac = fragment_material_params.prim_lod_frac;
    inputs.noise = 0.0;
    inputs.k4 = 0.0;
    inputs.k5 = 0.0;

    let params = CombineParams(fragment_combine_params.low, fragment_combine_params.high);
    let result = run_one_cycle(params, inputs);

    // Alpha-compare production card §3c: real post-combiner, pre-output
    // discard gate. Operates on the combiner's own output alpha (its `.a`
    // channel), matching `alpha_compare.rs`'s doc framing of alpha compare
    // as a post-combine gate -- not the raw vertex/texel alpha. `noise_byte`
    // is always `0u` (mode is guaranteed 0 or 1 by CPU-side rejection, see
    // struct doc above); `copy_cycle_rgba16` is always `0u` (no copy-cycle
    // triangle path exists in this pipeline yet).
    let alpha_u32 = u32(clamp(result.combiner_color.a, 0.0, 1.0) * 255.0 + 0.5);
    let alpha_compare_passed = alpha_compare_passes(alpha_u32);
    // Zero fragment coverage (`CVG_X_ALPHA` multiplying full pixel coverage
    // to 0) discards the fragment before color/depth write, matching N64 RDP
    // hardware and fn64's CPU rasterizers (`targets/texrect/fragment.rs`,
    // `targets/raw_triangle.rs`). Without this discard, cutout sprites such
    // as HUD bars and crowd billboards write opaque black on transparent
    // texels when `alpha_compare` is disabled.
    let zero_cvg_discard = fragment_coverage_params.coverage_times_alpha != 0u
        && coverage_times_alpha_value(COVERAGE_FULL, alpha_u32) == 0u;
    if (!alpha_compare_passed || zero_cvg_discard) {
        discard;
    }

    // Production coverage node 1: called after alpha compare's discard,
    // consistent with RT64's own real order (alpha compare first, its
    // coverage estimate second) -- see this crate's README for the
    // source-verified order statement. This repo's own data-flow is the
    // primary justification for placing this call last: coverage/
    // `alpha_coverage_select` composition only reads the already-computed
    // combiner alpha, never alpha-compare's outcome, so sequencing it after
    // the discard avoids computing coverage arithmetic for a fragment that
    // is about to be thrown away -- a dead-work ordering choice, not a
    // correctness one.
    // `pixel_count` is always `COVERAGE_FULL` (8u) and `memory_count` is
    // always `0u`: this slice's rasterizer produces only whole-pixel
    // coverage (no `CoverageMask` sub-pixel geometry, node 3, out of scope)
    // and no framebuffer-read mechanism exists to supply a real `memory`
    // value (node 2, out of scope). The `0u` is NOT a stand-in for an
    // unknown memory coverage: the host admits an image-reading draw only
    // when no output depends on that term (struct doc above), so the value
    // passed here cannot change any result the draw produces.
    let coverage = coverage_fragment_fn(
        COVERAGE_FULL,
        0u,
        fragment_coverage_params.image_read_enabled,
        fragment_coverage_params.force_blend,
        fragment_coverage_params.antialias_enabled,
        fragment_coverage_params.coverage_destination,
        fragment_coverage_params.coverage_times_alpha,
        fragment_coverage_params.alpha_coverage_select,
        alpha_u32,
    );

    var output: FragmentOutput;
    output.color = result.combiner_color;
    if (fragment_coverage_params.alpha_coverage_select != 0u) {
        output.color.a = f32(coverage.adjusted_alpha) / 255.0;
    }

    // Blend-cycle composite, gated on the SAME `blend_enabled`
    // `coverage_fragment_fn` already computed above -- no second gate.
    // `cycle_count == 0u` (Copy/Fill) is `blend_fragment_cycle_fn`'s own
    // internal bypass (returns `output.color` unchanged), matching
    // `crate::blend::blend_fragment`'s identical short-circuit.
    //
    // Framebuffer-blend Slice B: when `has_framebuffer_color != 0u`, this
    // fragment's active cycle(s) selected `BlendColorInput::Framebuffer` on
    // `P`/`M` -- `blend_fragment_memory_composite_fn` runs INSTEAD OF
    // `blend_fragment_cycle_fn` (never chained after it; see that
    // function's own doc for why), taking the pre-blend combiner color
    // (`output.color`, unmodified by `blend_fragment_cycle_fn`, which never
    // runs on this branch) and the decoded destination sample from
    // `framebuffer_color_snapshot`.
    if (fragment_blend_params.has_framebuffer_color != 0u) {
        let px = u32(position.x);
        let py = u32(position.y);
        let word_index = py * fragment_blend_params.row_stride_words + px;
        let packed = framebuffer_color_snapshot[word_index];
        let dst = vec4<f32>(
            f32(packed & 0xffu) / 255.0,
            f32((packed >> 8u) & 0xffu) / 255.0,
            f32((packed >> 16u) & 0xffu) / 255.0,
            f32((packed >> 24u) & 0xffu) / 255.0,
        );
        output.color = blend_fragment_memory_composite_fn(
            fragment_blend_params.cycle_count,
            fragment_blend_params.cycle0_p,
            fragment_blend_params.cycle0_a,
            fragment_blend_params.cycle0_m,
            fragment_blend_params.cycle0_b,
            fragment_blend_params.cycle1_p,
            fragment_blend_params.cycle1_a,
            fragment_blend_params.cycle1_m,
            fragment_blend_params.cycle1_b,
            output.color,
            color.a,
            fragment_blend_params.blend_color,
            fragment_blend_params.fog_color,
            coverage.blend_enabled,
            dst,
        );
    } else {
        output.color = blend_fragment_cycle_fn(
            fragment_blend_params.cycle_count,
            fragment_blend_params.cycle0_p,
            fragment_blend_params.cycle0_a,
            fragment_blend_params.cycle0_m,
            fragment_blend_params.cycle0_b,
            fragment_blend_params.cycle1_p,
            fragment_blend_params.cycle1_a,
            fragment_blend_params.cycle1_m,
            fragment_blend_params.cycle1_b,
            output.color,
            color.a,
            fragment_blend_params.blend_color,
            fragment_blend_params.fog_color,
            coverage.blend_enabled,
        );
    }

    output.tmem_sample_status = vec4<f32>(0.0);
    return output;
}
