//! Cached presenter for the shell's original-aspect and zoom-to-fill policies.
//!
//! A fit derived from the uploaded texture extent is a square-pixel
//! assumption, but an N64 VI field's sample dimensions do not define its
//! display aspect: for example, a 639x237 field is still presented as the
//! original 4:3 picture. This presenter samples the unchanged uploaded field
//! into either a centered 4:3 viewport or the complete surface when the
//! player explicitly enables zoom-to-fill. GPU objects are retained across
//! frames; only a [`Presenter`] buffer resize, which replaces the sampled
//! texture, rebuilds the two display-filter bind groups.
//!
//! Each axis is filtered on its own. A minified axis (a 4x or 8x field in a
//! smaller window) integrates the exact source footprint of the destination
//! pixel, a box filter, under either display filter; texture sampling with a
//! single tap would alias there. A magnified axis uses nearest texels for
//! [`DisplayFilter::Sharp`] and bilinear weights for
//! [`DisplayFilter::Smooth`]. Every tap is a `textureLoad` of the
//! `Rgba8UnormSrgb` field, so all weighting happens in linear light and does
//! not depend on a GPU's sampler precision.
//!
//! [`AntiAliasing::Fxaa`] first runs a luma-edge FXAA pass over the field at
//! its own resolution into a retained intermediate texture, which the
//! resampling pass then reads instead of the field. The intermediate is
//! rebuilt only when the field's extent changes. [`AntiAliasing::Off`] runs
//! the resampling pass alone.

use crate::present::{PresentError, PresentOutcome, Presenter};
use crate::video_config::{AntiAliasing, DisplayFilter, VideoConfig};

const SHADER: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    // The three fullscreen-triangle vertices stay explicit rather than
    // indexed out of a function-local array: runtime indexing into one is a
    // portability hazard across shader backends, and three cases cost
    // nothing.
    var position: vec2<f32>;
    switch index {
        case 0u: { position = vec2<f32>(-1.0, -1.0); }
        case 1u: { position = vec2<f32>( 3.0, -1.0); }
        default: { position = vec2<f32>(-1.0,  3.0); }
    }
    var output: VertexOutput;
    output.position = vec4<f32>(position, 0.0, 1.0);
    output.uv = position * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    return output;
}

struct PresentParams {
    viewport: vec2<u32>,
    // 0 = Sharp, 1 = Smooth; only magnified axes read it.
    smooth_filter: u32,
    _pad: u32,
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: PresentParams;

const BOX: u32 = 0u;
const BILINEAR: u32 = 1u;
const NEAREST: u32 = 2u;
const BOX_STRATIFIED: u32 = 3u;
// Exact analytic box integration covers every practical scale (up to 16x
// minification, e.g. 8x 5112x1896 down to 320x118). Pathological tiny
// viewports (e.g. a 1x1 minimized surface) fall back to 16 stratified taps
// per axis so one fragment never issues millions of loads.
const MAX_BOX_TAPS: i32 = 16;

struct Axis {
    kind: u32,
    first: i32,
    count: i32,
    // BOX / BOX_STRATIFIED: footprint [lo, hi) in source texels.
    // BILINEAR: weight of the second tap.
    lo: f32,
    hi: f32,
}

fn make_axis(index: f32, source: i32, destination: f32) -> Axis {
    let ratio = f32(source) / destination;
    if ratio > 1.0 {
        let lo = index * ratio;
        let hi = (index + 1.0) * ratio;
        let first = i32(floor(lo));
        let count = i32(ceil(hi)) - first;
        if count <= MAX_BOX_TAPS {
            return Axis(BOX, first, count, lo, hi);
        }
        return Axis(BOX_STRATIFIED, first, MAX_BOX_TAPS, lo, hi);
    }
    let center = (index + 0.5) * ratio;
    if params.smooth_filter == 1u {
        let t = center - 0.5;
        let first = i32(floor(t));
        return Axis(BILINEAR, first, 2, t - floor(t), 0.0);
    }
    return Axis(NEAREST, i32(floor(center)), 1, 0.0, 0.0);
}

fn axis_texel(axis: Axis, k: i32, limit: i32) -> i32 {
    if axis.kind == BOX_STRATIFIED {
        let u = axis.lo + (f32(k) + 0.5) * (axis.hi - axis.lo) / f32(axis.count);
        return clamp(i32(floor(u)), 0, limit - 1);
    }
    return clamp(axis.first + k, 0, limit - 1);
}

fn axis_weight(axis: Axis, k: i32) -> f32 {
    switch axis.kind {
        case 0u: {
            let i = f32(axis.first + k);
            return max(0.0, min(i + 1.0, axis.hi) - max(i, axis.lo)) / (axis.hi - axis.lo);
        }
        case 1u: {
            return select(1.0 - axis.lo, axis.lo, k == 1);
        }
        case 3u: {
            return 1.0 / f32(axis.count);
        }
        default: {
            return 1.0;
        }
    }
}

@fragment
fn fs_main(input: VertexOutput) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(frame));
    let destination = vec2<f32>(max(params.viewport, vec2<u32>(1u)));
    // Interpolated at the pixel center, uv * destination is index + 1/2.
    let index = floor(input.uv * destination);
    let x = make_axis(index.x, size.x, destination.x);
    let y = make_axis(index.y, size.y, destination.y);
    var color = vec4<f32>(0.0);
    for (var j = 0; j < y.count; j++) {
        let wy = axis_weight(y, j);
        let ty = axis_texel(y, j, size.y);
        for (var i = 0; i < x.count; i++) {
            let tx = axis_texel(x, i, size.x);
            color += textureLoad(frame, vec2<i32>(tx, ty), 0) * (axis_weight(x, i) * wy);
        }
    }
    return color;
}
"#;

/// Luma-edge FXAA in the 3.11 "quality" shape (Lottes, NVIDIA whitepaper,
/// 2009/2011): a local-contrast gate, a horizontal/vertical edge decision
/// from second differences of the 3x3 luma, an endpoint search along the
/// edge, and a sub-pixel blend. Every tap is a `textureLoad` of the
/// `Rgba8UnormSrgb` field, so blends are linear light; luma is Rec. 709 over
/// gamma-2 approximated values so the contrast thresholds act on perceived
/// steps. A pixel below the contrast gate is returned unchanged.
const FXAA_SHADER: &str = r#"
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

// Contrast gate: skip pixels whose local luma range is below
// max(EDGE_MIN, EDGE_RELATIVE * local maximum).
const EDGE_RELATIVE: f32 = 0.125;
const EDGE_MIN: f32 = 0.0312;
const SUBPIXEL: f32 = 0.75;
const SEARCH_STEPS: i32 = 8;

fn load(p: vec2<i32>) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(frame));
    return textureLoad(frame, clamp(p, vec2<i32>(0), size - 1), 0);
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
"#;

const PARAMS_BYTES: u64 = 16;

fn params_bytes(viewport: PresentationViewport, filter: DisplayFilter) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[0..4].copy_from_slice(&viewport.width.to_le_bytes());
    bytes[4..8].copy_from_slice(&viewport.height.to_le_bytes());
    bytes[8..12].copy_from_slice(&u32::from(filter == DisplayFilter::Smooth).to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::{presentation_viewport, PresentationViewport, FXAA_SHADER, SHADER};
    use crate::video_config::FrameShape;

    #[test]
    fn presentation_shader_validates_with_the_shipped_naga_line() {
        for (name, source) in [("presentation", SHADER), ("FXAA", FXAA_SHADER)] {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|error| panic!("{name} WGSL parses: {error}"));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            )
            .validate(&module)
            .unwrap_or_else(|error| panic!("{name} WGSL validates: {error:?}"));
        }
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn display_filter_samples_the_same_two_texels_on_gpu() {
        use crate::present::pollster_block_on;
        use crate::video_config::DisplayFilter::{Sharp, Smooth};
        use std::time::Duration;

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        let (device, queue) = pollster_block_on(adapter.request_device(&Default::default()))
            .expect("host graphics device");
        let surface_format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let texture = |width, format, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let source = texture(
            2,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
            source.as_image_copy(),
            &[0, 144, 178, 255, 255, 144, 178, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            source.size(),
        );
        let output = texture(
            4,
            surface_format,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let view = output.create_view(&Default::default());
        let mut renderer =
            super::FramePresenter::from_texture(&device, &queue, &source, surface_format);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 3 * 256,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        for (i, filter) in [Sharp, Smooth, Sharp].into_iter().enumerate() {
            renderer.encode(
                &mut encoder,
                &view,
                presentation_viewport((4, 1), FrameShape::Stretch),
                filter,
            );
            encoder.copy_texture_to_buffer(
                output.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: i as u64 * 256,
                        bytes_per_row: Some(256),
                        rows_per_image: Some(1),
                    },
                },
                output.size(),
            );
        }
        queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        let timeout = Duration::from_secs(10);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        let reds = |row: usize| [0, 1, 2, 3].map(|x| data[row * 256 + 4 * x + 2]);
        // Opaque black/white endpoints alone would pass even with a missing sRGB encode.
        for row in 0..3 {
            for pixel in data[row * 256..row * 256 + 16].chunks_exact(4) {
                assert_eq!([pixel[0], pixel[1], pixel[3]], [178, 144, 255]);
            }
        }
        let info = adapter.get_info();
        eprintln!(
            "{} ({:?}) sharp={:?} smooth={:?}",
            info.name,
            info.backend,
            reds(0),
            reds(1)
        );
        assert_eq!(reds(0), [0, 0, 255, 255]);
        assert_eq!(reds(2), reds(0));
        let [black, quarter, three_quarters, white] = reds(1);
        assert_eq!([black, white], [0, 255]);
        // Linear-light 1/4 and 3/4 become approximately 137 and 225 in sRGB.
        assert!(
            (135..=139).contains(&quarter) && (223..=227).contains(&three_quarters),
            "{:?}",
            reds(1)
        );
    }

    /// Render `source_rgba` (an `Rgba8UnormSrgb` field) into a `width` x
    /// `height` viewport and return the output's RGBA bytes.
    fn render_field(
        source: (u32, u32, &[u8]),
        target: (u32, u32),
        filter: crate::video_config::DisplayFilter,
    ) -> Vec<u8> {
        render_field_styled(
            source,
            target,
            filter,
            crate::video_config::AntiAliasing::Off,
        )
    }

    fn render_field_styled(
        source: (u32, u32, &[u8]),
        target: (u32, u32),
        filter: crate::video_config::DisplayFilter,
        anti_aliasing: crate::video_config::AntiAliasing,
    ) -> Vec<u8> {
        use crate::present::pollster_block_on;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default()))
            .expect("host graphics adapter");
        let (device, queue) = pollster_block_on(adapter.request_device(&Default::default()))
            .expect("host graphics device");
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let texture = |(width, height), usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let (sw, sh, rgba) = source;
        let field = texture(
            (sw, sh),
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        queue.write_texture(
            field.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(sw * 4),
                rows_per_image: Some(sh),
            },
            field.size(),
        );
        let output = texture(
            target,
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        );
        let mut renderer = super::FramePresenter::from_texture(&device, &queue, &field, format);
        let pitch = (target.0 * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(pitch) * u64::from(target.1),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        renderer.encode_styled(
            &mut encoder,
            &output.create_view(&Default::default()),
            presentation_viewport(target, FrameShape::Stretch),
            filter,
            anti_aliasing,
        );
        encoder.copy_texture_to_buffer(
            output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(target.1),
                },
            },
            output.size(),
        );
        queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        let timeout = std::time::Duration::from_secs(10);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let data = readback.slice(..).get_mapped_range().unwrap();
        data.chunks_exact(pitch as usize)
            .flat_map(|row| row[..target.0 as usize * 4].to_vec())
            .collect()
    }

    /// FXAA blends across a one-pixel-step diagonal staircase in linear
    /// light and returns every pixel below its contrast gate untouched, so a
    /// flat field passes through byte for byte.
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn fxaa_smooths_a_diagonal_staircase_and_leaves_flat_color_unchanged() {
        use crate::video_config::AntiAliasing::{Fxaa, Off};
        use crate::video_config::DisplayFilter::Sharp;
        const SIZE: u32 = 32;
        // A 1:3 staircase edge between dark and light, as an aliased
        // rasterizer draws it.
        let inside = |x: u32, y: u32| 3 * y < x + 16;
        let staircase: Vec<u8> = (0..SIZE * SIZE)
            .flat_map(|i| {
                if inside(i % SIZE, i / SIZE) {
                    [230, 230, 230, 255]
                } else {
                    [20, 20, 20, 255]
                }
            })
            .collect();
        let field = (SIZE, SIZE, staircase.as_slice());
        let plain = render_field_styled(field, (SIZE, SIZE), Sharp, Off);
        assert_eq!(plain, staircase, "1:1 Sharp presentation copies the field");
        let smoothed = render_field_styled(field, (SIZE, SIZE), Sharp, Fxaa);
        let mut blended = 0;
        for y in 0..SIZE {
            for x in 0..SIZE {
                let i = ((y * SIZE + x) * 4) as usize;
                let pixel = &smoothed[i..i + 4];
                assert_eq!(pixel[3], 255);
                if pixel != &staircase[i..i + 4] {
                    // Only pixels beside the edge may change.
                    let near = (0..SIZE).any(|x2| {
                        (x2 as i32 - x as i32).abs() <= 1
                            && [y.saturating_sub(1), y, (y + 1).min(SIZE - 1)]
                                .iter()
                                .any(|&y2| inside(x2, y2) != inside(x, y))
                    });
                    assert!(near, "({x}, {y}) changed away from the edge: {pixel:?}");
                    if (40..=210).contains(&pixel[0]) {
                        blended += 1;
                    }
                }
            }
        }
        // The edge crosses about 32 columns; most of its pixels blend.
        assert!(blended >= 24, "only {blended} edge pixels blended");

        let flat: Vec<u8> = [32, 144, 178, 255].repeat((SIZE * SIZE) as usize);
        let field = (SIZE, SIZE, flat.as_slice());
        assert_eq!(render_field_styled(field, (SIZE, SIZE), Sharp, Fxaa), flat);
    }

    /// Manual sample export through the real presentation path: each
    /// `in.ppm:out.ppm` pair in `FN64_FXAA_SAMPLES` (comma separated) is
    /// presented 1:1 with FXAA. Without the variable this test does nothing.
    #[test]
    #[ignore = "manual: requires a host graphics adapter and FN64_FXAA_SAMPLES"]
    fn fxaa_export_samples() {
        use crate::video_config::{AntiAliasing, AntiAliasing::Fxaa, DisplayFilter::Sharp};
        let Some(pairs) = std::env::var_os("FN64_FXAA_SAMPLES") else {
            eprintln!("FN64_FXAA_SAMPLES unset; nothing exported");
            return;
        };
        for pair in pairs.to_str().expect("UTF-8 sample paths").split(',') {
            let (input, output) = pair.split_once(':').expect("in.ppm:out.ppm");
            let data = std::fs::read(input).expect("read sample PPM");
            let header: Vec<&[u8]> = data.splitn(5, |b| b.is_ascii_whitespace()).collect();
            assert_eq!(header[0], b"P6", "{input} is not a binary PPM");
            let number =
                |field: &[u8]| -> u32 { std::str::from_utf8(field).unwrap().parse().unwrap() };
            let (width, height) = (number(header[1]), number(header[2]));
            let rgb = &data[data.len() - (width * height * 3) as usize..];
            let rgba: Vec<u8> = rgb
                .chunks_exact(3)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect();
            let started = std::time::Instant::now();
            let out = render_field_styled((width, height, &rgba), (width, height), Sharp, Fxaa);
            eprintln!(
                "{input} -> {output}: {width}x{height} in {:?}",
                started.elapsed()
            );
            let mut file = format!("P6\n{width} {height}\n255\n").into_bytes();
            file.extend(out.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]));
            std::fs::write(output, file).expect("write FXAA sample");
            for (name, mode) in [("off", AntiAliasing::Off), ("fxaa", Fxaa)] {
                let mut waits = time_presentation((width, height, &rgba), mode, 20);
                waits.sort_unstable();
                eprintln!(
                    "  warm 1:1 present+wait {name}: p50={:?} min={:?} max={:?}",
                    waits[waits.len() / 2],
                    waits[0],
                    waits[waits.len() - 1]
                );
            }
        }
    }

    /// Wall time of `reps` warm submit-and-wait presentations of one field.
    fn time_presentation(
        source: (u32, u32, &[u8]),
        anti_aliasing: crate::video_config::AntiAliasing,
        reps: usize,
    ) -> Vec<std::time::Duration> {
        use crate::present::pollster_block_on;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster_block_on(adapter.request_device(&Default::default())).unwrap();
        let (width, height, rgba) = source;
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let texture = |usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let field = texture(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST);
        queue.write_texture(
            field.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            field.size(),
        );
        let output = texture(wgpu::TextureUsages::RENDER_ATTACHMENT);
        let view = output.create_view(&Default::default());
        let mut renderer = super::FramePresenter::from_texture(&device, &queue, &field, format);
        let viewport = presentation_viewport((width, height), FrameShape::Stretch);
        let mut waits = Vec::with_capacity(reps);
        for rep in 0..=reps {
            let mut encoder = device.create_command_encoder(&Default::default());
            renderer.encode_styled(
                &mut encoder,
                &view,
                viewport,
                crate::video_config::DisplayFilter::Sharp,
                anti_aliasing,
            );
            let started = std::time::Instant::now();
            let submission = queue.submit([encoder.finish()]);
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(submission),
                    timeout: Some(std::time::Duration::from_secs(10)),
                })
                .unwrap();
            if rep > 0 {
                waits.push(started.elapsed());
            }
        }
        waits
    }

    /// A minified axis integrates the destination pixel's source footprint
    /// in linear light under both filters; point sampling would alias the
    /// one-texel pattern to solid black or white.
    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn minified_axes_box_filter_one_texel_patterns_in_linear_light() {
        use crate::video_config::DisplayFilter::{Sharp, Smooth};
        let pixel = |on: bool| {
            if on {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            }
        };
        let checker: Vec<u8> = (0..64)
            .flat_map(|i| pixel((i % 8 + i / 8) % 2 == 1))
            .collect();
        let stripes: Vec<u8> = (0..8).flat_map(|i| pixel(i % 2 == 1)).collect();
        // Linear 1/2 is sRGB 187.5. Over 8 -> 3 texels the footprints hold
        // 3/8, 1/2 and 5/8 white: sRGB 164.8, 187.5 and 207.2.
        let near = |value: u8, expected: f32| (f32::from(value) - expected).abs() <= 2.0;
        for filter in [Sharp, Smooth] {
            let gray = render_field((8, 8, &checker), (2, 2), filter);
            for pixel in gray.chunks_exact(4) {
                assert!(
                    pixel[..3].iter().all(|&v| near(v, 187.5)),
                    "{filter:?} {gray:?}"
                );
                assert_eq!(pixel[3], 255);
            }
            // The source row is magnified 1 -> 2 at the same time.
            let thirds = render_field((8, 1, &stripes), (3, 2), filter);
            for row in thirds.chunks_exact(12) {
                for (pixel, expected) in row.chunks_exact(4).zip([164.8, 187.5, 207.2]) {
                    assert!(
                        pixel[..3].iter().all(|&v| near(v, expected)),
                        "{filter:?} {thirds:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn wide_game_camera_fits_its_own_aspect_even_on_ultrawide_screens() {
        assert_eq!(
            presentation_viewport((1920, 1080), FrameShape::Widescreen),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            presentation_viewport((2560, 1080), FrameShape::Widescreen),
            PresentationViewport {
                x: 320,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            presentation_viewport((960, 720), FrameShape::Widescreen),
            PresentationViewport {
                x: 0,
                y: 90,
                width: 960,
                height: 540
            }
        );
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn screenshot_reads_the_game_viewport_at_both_camera_aspects() {
        use crate::present::pollster_block_on;
        use crate::video_config::{CameraAspect, DisplayFilter, VideoConfig};
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster_block_on(adapter.request_device(&Default::default())).unwrap();
        let source = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let markers = [
            [32, 144, 178, 255],
            [200, 35, 50, 255],
            [17, 91, 153, 255],
            [93, 177, 23, 255],
        ];
        queue.write_texture(
            source.as_image_copy(),
            &markers.concat(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(2),
            },
            source.size(),
        );
        for format in [
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let mut renderer =
                super::FramePresenter::from_texture(&device, &queue, &source, format);
            for (camera, width) in [(CameraAspect::Original, 24), (CameraAspect::Widescreen, 32)] {
                let mut video = VideoConfig {
                    field_camera: camera,
                    anti_aliasing: crate::video_config::AntiAliasing::Off,
                    ..VideoConfig::default()
                };
                let shot = renderer
                    .read_game_viewport(&device, &queue, (32, 18), &video)
                    .unwrap();
                assert_eq!((shot.width, shot.height), (width, 18));
                for y in 0..18 {
                    for x in 0..width {
                        let offset = ((y * width + x) * 4) as usize;
                        let marker = usize::from(y >= 9) * 2 + usize::from(x >= width / 2);
                        assert_eq!(shot.rgba[offset..offset + 4], markers[marker]);
                    }
                }
                video.display_filter = DisplayFilter::Smooth;
                let smooth = renderer
                    .read_game_viewport(&device, &queue, (32, 18), &video)
                    .unwrap();
                let middle = ((width / 2 - 1) * 4) as usize;
                assert!(smooth.rgba[middle] > markers[0][0] && smooth.rgba[middle] < markers[1][0]);
                assert_eq!(&smooth.rgba[..4], &markers[0]);
            }
        }
    }

    #[test]
    fn original_policy_ignores_wide_vi_sample_geometry() {
        // WM2000's observed source field is 639x237 at this seam. Source
        // dimensions deliberately are not an input: they describe samples,
        // while this function owns host display geometry.
        assert_eq!(
            presentation_viewport((1280, 720), FrameShape::Original),
            PresentationViewport {
                x: 160,
                y: 0,
                width: 960,
                height: 720,
            }
        );
    }

    #[test]
    fn original_policy_letterboxes_portrait_surfaces_at_four_by_three() {
        assert_eq!(
            presentation_viewport((600, 800), FrameShape::Original),
            PresentationViewport {
                x: 0,
                y: 175,
                width: 600,
                height: 450,
            }
        );
    }

    #[test]
    fn zoom_fill_still_uses_the_complete_surface() {
        assert_eq!(
            presentation_viewport((1280, 720), FrameShape::Stretch),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            }
        );
    }

    #[test]
    fn ultrawide_frame_shape_fits_21_by_9_on_wider_and_narrower_surfaces() {
        assert_eq!(
            presentation_viewport((2520, 1080), FrameShape::Ultrawide),
            PresentationViewport {
                x: 0,
                y: 0,
                width: 2520,
                height: 1080,
            }
        );
        assert_eq!(
            presentation_viewport((1920, 1080), FrameShape::Ultrawide),
            PresentationViewport {
                x: 0,
                y: 129,
                width: 1920,
                height: 822,
            }
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationViewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Derive host composition bounds without consulting the VI sample extent.
///
/// The default is the original N64 4:3 display aspect. Zoom-fill deliberately
/// occupies the complete surface and therefore retains its existing stretch
/// semantics. Inputs are clamped because winit can transiently report a zero
/// dimension while a window is minimized.
pub fn presentation_viewport(
    surface_size: (u32, u32),
    shape: crate::video_config::FrameShape,
) -> PresentationViewport {
    use crate::video_config::FrameShape;
    let (surface_width, surface_height) = (surface_size.0.max(1), surface_size.1.max(1));
    if shape == FrameShape::Stretch {
        return PresentationViewport {
            x: 0,
            y: 0,
            width: surface_width,
            height: surface_height,
        };
    }

    let (n, d) = match shape {
        FrameShape::Widescreen => (16u64, 9u64),
        FrameShape::Ultrawide => (21u64, 9u64),
        FrameShape::Original => (4u64, 3u64),
        FrameShape::Stretch => unreachable!("handled above"),
    };
    let (sw, sh) = (u64::from(surface_width), u64::from(surface_height));
    let (width, height) = if sw * d >= sh * n {
        ((sh * n / d) as u32, surface_height)
    } else {
        (surface_width, (sw * d / n) as u32)
    };
    let height = height.max(1);
    PresentationViewport {
        x: (surface_width - width) / 2,
        y: (surface_height - height) / 2,
        width,
        height,
    }
}

pub struct FramePresenter {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    queue: wgpu::Queue,
    /// One parameter buffer per display filter, so a Sharp and a Smooth
    /// encode can share one submission. Each holds the viewport it was last
    /// written with; encodes of one filter with different viewports must not
    /// share a submission, since queue writes land before it.
    params: [(wgpu::Buffer, Option<PresentationViewport>); 2],
    bind_groups: [wgpu::BindGroup; 2],
    texture_extent: wgpu::Extent3d,
    surface_format: wgpu::TextureFormat,
    device: wgpu::Device,
    source: wgpu::Texture,
    /// Built on the first FXAA frame; its target follows the field extent.
    fxaa: Option<Fxaa>,
}

struct Fxaa {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    target: Option<FxaaTarget>,
}

/// The anti-aliased copy of one field extent and the bind groups that read
/// the field into it and the copy out of it.
struct FxaaTarget {
    extent: wgpu::Extent3d,
    view: wgpu::TextureView,
    input: wgpu::BindGroup,
    present: [wgpu::BindGroup; 2],
}

pub struct GameScreenshot {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl FramePresenter {
    pub fn new(presenter: &Presenter) -> Self {
        Self::from_texture(
            presenter.device(),
            presenter.queue(),
            presenter.texture(),
            presenter.surface_texture_format(),
        )
    }

    fn from_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fn64 frame presentation shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64 frame presentation bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PARAMS_BYTES),
                    },
                    count: None,
                },
            ],
        });
        let params = [DisplayFilter::Sharp, DisplayFilter::Smooth].map(|filter| {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("fn64 frame presentation parameters"),
                size: PARAMS_BYTES,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let unset = PresentationViewport {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
            queue.write_buffer(&buffer, 0, &params_bytes(unset, filter));
            (buffer, None)
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fn64 frame presentation pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("fn64 frame presentation pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let texture_extent = texture.size();
        let bind_groups = params
            .each_ref()
            .map(|(buffer, _)| Self::make_bind_group(device, &bind_group_layout, buffer, texture));
        Self {
            pipeline,
            bind_group_layout,
            queue: queue.clone(),
            params,
            bind_groups,
            texture_extent,
            surface_format,
            device: device.clone(),
            source: texture.clone(),
            fxaa: None,
        }
    }

    fn fxaa_target(&mut self) -> &FxaaTarget {
        let device = &self.device;
        let fxaa = self.fxaa.get_or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("fn64 FXAA shader"),
                source: wgpu::ShaderSource::Wgsl(FXAA_SHADER.into()),
            });
            let bind_group_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("fn64 FXAA bind group layout"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    }],
                });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("fn64 FXAA pipeline layout"),
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("fn64 FXAA pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.source.format(),
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
            Fxaa {
                pipeline,
                bind_group_layout,
                target: None,
            }
        });
        let extent = self.source.size();
        if fxaa
            .target
            .as_ref()
            .is_none_or(|target| target.extent != extent)
        {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("fn64 FXAA field"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.source.format(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let source_view = self.source.create_view(&Default::default());
            let input = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fn64 FXAA input bind group"),
                layout: &fxaa.bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&source_view),
                }],
            });
            let present = self.params.each_ref().map(|(buffer, _)| {
                Self::make_bind_group(device, &self.bind_group_layout, buffer, &texture)
            });
            fxaa.target = Some(FxaaTarget {
                extent,
                view: texture.create_view(&Default::default()),
                input,
                present,
            });
        }
        fxaa.target.as_ref().expect("target was just ensured")
    }

    fn make_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        params: &wgpu::Buffer,
        texture: &wgpu::Texture,
    ) -> wgpu::BindGroup {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64 frame presentation bind group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: params.as_entire_binding(),
                },
            ],
        })
    }

    fn refresh_texture(&mut self, presenter: &Presenter) {
        let texture_extent = presenter.texture().size();
        if texture_extent != self.texture_extent {
            self.bind_groups = self.params.each_ref().map(|(buffer, _)| {
                Self::make_bind_group(
                    presenter.device(),
                    &self.bind_group_layout,
                    buffer,
                    presenter.texture(),
                )
            });
            self.texture_extent = texture_extent;
            self.source = presenter.texture().clone();
            // Retire cached FXAA input bind group whenever the presenter
            // swaps its source texture so an A -> B -> A extent cycle never
            // reuses the retired A texture when FXAA is re-enabled.
            if let Some(fxaa) = &mut self.fxaa {
                fxaa.target = None;
            }
        }
    }

    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        filter: DisplayFilter,
    ) {
        self.encode_styled(encoder, target, viewport, filter, AntiAliasing::Off);
    }

    /// [`Self::encode`] with an optional FXAA pass over the field first.
    pub fn encode_styled(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        viewport: PresentationViewport,
        filter: DisplayFilter,
        anti_aliasing: AntiAliasing,
    ) {
        let slot = usize::from(filter == DisplayFilter::Smooth);
        let bind_group = match anti_aliasing {
            AntiAliasing::Off => self.bind_groups[slot].clone(),
            AntiAliasing::Fxaa => {
                let fxaa_target = self.fxaa_target();
                let (view, input, present) = (
                    fxaa_target.view.clone(),
                    fxaa_target.input.clone(),
                    fxaa_target.present[slot].clone(),
                );
                let pipeline = &self.fxaa.as_ref().expect("built above").pipeline;
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("fn64 FXAA pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &input, &[]);
                pass.draw(0..3, 0..1);
                present
            }
        };
        let (buffer, written) = &mut self.params[slot];
        if *written != Some(viewport) {
            self.queue
                .write_buffer(buffer, 0, &params_bytes(viewport, filter));
            *written = Some(viewport);
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("fn64 frame presentation pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.set_viewport(
            viewport.x as f32,
            viewport.y as f32,
            viewport.width as f32,
            viewport.height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(viewport.x, viewport.y, viewport.width, viewport.height);
        pass.draw(0..3, 0..1);
    }

    pub fn render(
        &mut self,
        presenter: &mut Presenter,
        surface_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<PresentOutcome, PresentError> {
        self.refresh_texture(presenter);
        let viewport = presentation_viewport(surface_size, video.frame_shape());
        presenter.render_with(|encoder, target, _device, _queue| {
            self.encode_styled(
                encoder,
                target,
                viewport,
                video.display_filter,
                video.effective_anti_aliasing(),
            );
        })
    }

    pub fn prepare(&mut self, presenter: &Presenter) {
        self.refresh_texture(presenter);
    }

    pub fn screenshot(
        &mut self,
        presenter: &Presenter,
        surface_size: (u32, u32),
        video: &VideoConfig,
        staged_rgba: Option<&[u8]>,
    ) -> Result<GameScreenshot, crate::screenshot::CaptureError> {
        use crate::screenshot::CaptureError;
        if surface_size.0 == 0 || surface_size.1 == 0 {
            return Err(CaptureError::NoViewport);
        }
        self.refresh_texture(presenter);
        let source = presenter.texture();
        let (width, height) = (source.width() as usize, source.height() as usize);
        // A skipped surface acquisition can leave a newer VI field in CPU
        // staging. A device-staged field (`None`) is already in the texture.
        if let Some(staged_rgba) = staged_rgba {
            if staged_rgba.len() != width * height * 4 {
                return Err(CaptureError::MalformedFrame {
                    width,
                    height,
                    len: staged_rgba.len(),
                });
            }
            presenter.queue().write_texture(
                source.as_image_copy(),
                staged_rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(source.width() * 4),
                    rows_per_image: Some(source.height()),
                },
                source.size(),
            );
        }
        self.read_game_viewport(presenter.device(), presenter.queue(), surface_size, video)
    }

    fn read_game_viewport(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        surface_size: (u32, u32),
        video: &VideoConfig,
    ) -> Result<GameScreenshot, crate::screenshot::CaptureError> {
        use crate::screenshot::CaptureError;
        use wgpu::TextureFormat::*;
        let bgra = match self.surface_format {
            Bgra8UnormSrgb | Bgra8Unorm => true,
            Rgba8UnormSrgb | Rgba8Unorm => false,
            other => return Err(CaptureError::UnsupportedFormat(other)),
        };
        let PresentationViewport { width, height, .. } =
            presentation_viewport(surface_size, video.frame_shape());
        let limits = device.limits();
        let row_bytes = u64::from(width) * 4;
        let pitch = row_bytes.next_multiple_of(u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT));
        let buffer_bytes = pitch.checked_mul(u64::from(height));
        if width == 0
            || height == 0
            || width.max(height) > limits.max_texture_dimension_2d
            || pitch > u64::from(u32::MAX)
            || buffer_bytes
                .is_none_or(|size| size > limits.max_buffer_size || size > usize::MAX as u64)
        {
            return Err(CaptureError::Readback(format!(
                "viewport {width}x{height} exceeds device limits"
            )));
        }
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64 game screenshot"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.surface_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64 game screenshot readback"),
            size: pitch * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        self.encode_styled(
            &mut encoder,
            &target.create_view(&Default::default()),
            PresentationViewport {
                x: 0,
                y: 0,
                width,
                height,
            },
            video.display_filter,
            video.effective_anti_aliasing(),
        );
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch as u32),
                    rows_per_image: Some(height),
                },
            },
            target.size(),
        );
        let submission = queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        let timeout = std::time::Duration::from_secs(5);
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .map_err(|e| CaptureError::Readback(e.to_string()))?;
        rx.recv_timeout(timeout)
            .map_err(|e| CaptureError::Readback(e.to_string()))?
            .map_err(|e| CaptureError::Readback(e.to_string()))?;
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|e| CaptureError::Readback(e.to_string()))?;
        let mut rgba = Vec::with_capacity(row_bytes as usize * height as usize);
        for row in mapped.chunks_exact(pitch as usize) {
            rgba.extend_from_slice(&row[..row_bytes as usize]);
        }
        if bgra {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        Ok(GameScreenshot {
            width,
            height,
            rgba,
        })
    }
}
