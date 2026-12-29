// Luma-edge FXAA in the 3.11 "quality" shape (Lottes, NVIDIA whitepaper,
// 2009/2011): a local-contrast gate, a horizontal/vertical edge decision
// from second differences of the 3x3 luma, an endpoint search along the
// edge, and a sub-pixel blend. Every tap is a `textureLoad` of the
// `Rgba8UnormSrgb` field, so blends are linear light; luma is Rec. 709 over
// gamma-2 approximated values so the contrast thresholds act on perceived
// steps. A pixel below the contrast gate is returned unchanged.

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var position: vec2<f32>;
    switch index {
        case 0u: { position = vec2<f32>(-1.0, -1.0); }
        case 1u: { position = vec2<f32>( 3.0, -1.0); }
        default: { position = vec2<f32>(-1.0,  3.0); }
    }
    var output: VertexOutput;
    output.position = vec4<f32>(position, 0.0, 1.0);
    return output;
}

@group(0) @binding(0) var frame: texture_2d<f32>;

// The final two words of PresentParams pack (left, top) and (right, bottom).
@group(0) @binding(1) var<uniform> present: array<vec4<u32>, 2>;
var<private> region: vec4<i32>;

// Contrast gate: skip pixels whose local luma range is below
// max(EDGE_MIN, EDGE_RELATIVE * local maximum).
const EDGE_RELATIVE: f32 = 0.125;
const EDGE_MIN: f32 = 0.0312;
const SUBPIXEL: f32 = 0.75;
const SEARCH_STEPS: i32 = 8;

fn load(p: vec2<i32>) -> vec4<f32> {
    return textureLoad(frame, clamp(p, region.xy, region.zw - 1), 0);
}

fn luma(color: vec4<f32>) -> f32 {
    return dot(sqrt(max(color.rgb, vec3<f32>(0.0))), vec3<f32>(0.2126, 0.7152, 0.0722));
}

// Bilinear in linear light; `p` is in pixels with centres at n + 0.5.
fn bilinear(p: vec2<f32>) -> vec4<f32> {
    let t = p - 0.5;
    let base = vec2<i32>(floor(t));
    let f = t - floor(t);
    let top = mix(load(base), load(base + vec2<i32>(1, 0)), f.x);
    let bottom = mix(load(base + vec2<i32>(0, 1)), load(base + vec2<i32>(1, 1)), f.x);
    return mix(top, bottom, f.y);
}

fn search_step(i: i32) -> f32 {
    switch i {
        case 0, 1, 2, 3: { return 1.0; }
        case 4: { return 1.5; }
        case 5, 6: { return 2.0; }
        default: { return 4.0; }
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    region = vec4<i32>(0, 0, vec2<i32>(textureDimensions(frame)));
    return filter_field(input);
}

@fragment
fn fs_crop(input: VertexOutput) -> @location(0) vec4<f32> {
    let packed = present[1].zw;
    region = vec4<i32>(vec4<u32>(packed & vec2<u32>(65535u), packed >> vec2<u32>(16u)).xzyw);
    return filter_field(input);
}

fn filter_field(input: VertexOutput) -> vec4<f32> {
    let p = vec2<i32>(floor(input.position.xy));
    let center = load(p);
    let m = luma(center);
    let n = luma(load(p + vec2<i32>(0, -1)));
    let s = luma(load(p + vec2<i32>(0, 1)));
    let e = luma(load(p + vec2<i32>(1, 0)));
    let w = luma(load(p + vec2<i32>(-1, 0)));
    let high = max(m, max(max(n, s), max(e, w)));
    let low = min(m, min(min(n, s), min(e, w)));
    let range = high - low;
    if range < max(EDGE_MIN, high * EDGE_RELATIVE) {
        return center;
    }
    let nw = luma(load(p + vec2<i32>(-1, -1)));
    let ne = luma(load(p + vec2<i32>(1, -1)));
    let sw = luma(load(p + vec2<i32>(-1, 1)));
    let se = luma(load(p + vec2<i32>(1, 1)));

    // Sub-pixel aliasing: how far the centre stands out from its 3x3 mean.
    let mean = (2.0 * (n + s + e + w) + (nw + ne + sw + se)) / 12.0;
    let contrast = clamp(abs(mean - m) / range, 0.0, 1.0);
    let smoothed = contrast * contrast * (3.0 - 2.0 * contrast);
    let subpixel = smoothed * smoothed * SUBPIXEL;

    // Second differences down each column respond to a horizontal edge,
    // along each row to a vertical one.
    let horizontal_edge = abs(0.25 * nw - 0.5 * w + 0.25 * sw)
        + abs(0.5 * n - m + 0.5 * s)
        + abs(0.25 * ne - 0.5 * e + 0.25 * se);
    let vertical_edge = abs(0.25 * nw - 0.5 * n + 0.25 * ne)
        + abs(0.5 * w - m + 0.5 * e)
        + abs(0.25 * sw - 0.5 * s + 0.25 * se);
    let horizontal = horizontal_edge >= vertical_edge;

    // Which neighbour across the edge differs most.
    let before = select(w, n, horizontal);
    let after = select(e, s, horizontal);
    let gradient_before = abs(before - m);
    let gradient_after = abs(after - m);
    let toward_before = gradient_before >= gradient_after;
    let gradient = 0.25 * max(gradient_before, gradient_after);
    let across = select(vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0), horizontal)
        * select(1.0, -1.0, toward_before);
    let edge_luma = 0.5 * (m + select(after, before, toward_before));

    // Walk both ways along the edge, half a pixel across it, until the
    // luma leaves the edge's average by more than a quarter of its step.
    let along = select(vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), horizontal);
    let origin = vec2<f32>(p) + 0.5 + 0.5 * across;
    var end_a = origin - along;
    var end_b = origin + along;
    var delta_a = luma(bilinear(end_a)) - edge_luma;
    var delta_b = luma(bilinear(end_b)) - edge_luma;
    var done_a = abs(delta_a) >= gradient;
    var done_b = abs(delta_b) >= gradient;
    for (var i = 1; i < SEARCH_STEPS && !(done_a && done_b); i++) {
        let step = search_step(i);
        if !done_a {
            end_a -= along * step;
            delta_a = luma(bilinear(end_a)) - edge_luma;
            done_a = abs(delta_a) >= gradient;
        }
        if !done_b {
            end_b += along * step;
            delta_b = luma(bilinear(end_b)) - edge_luma;
            done_b = abs(delta_b) >= gradient;
        }
    }
    let here = vec2<f32>(p) + 0.5;
    let distance_a = dot(here - end_a, along);
    let distance_b = dot(end_b - here, along);
    let nearer_a = distance_a < distance_b;
    let nearest = min(distance_a, distance_b);
    let edge_offset = 0.5 - nearest / (distance_a + distance_b);
    // Blend only on the side of the edge whose endpoint luma moves the way
    // the centre's does; otherwise this pixel is the edge's far side.
    let centre_below = m < edge_luma;
    let end_delta = select(delta_b, delta_a, nearer_a);
    let edge_blend = select(0.0, edge_offset, (end_delta < 0.0) != centre_below);
    let offset = max(edge_blend, subpixel);
    return bilinear(here + across * offset);
}
