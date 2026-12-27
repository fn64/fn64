// Vertex stage for host-resolution replay (`fn64-host-replay-vertex`).
//
// Emits clip-space position with `clip.w == 1.0` so shared-edge coordinates
// never incur per-triangle `w` multiply/divide rounding drift and depth
// interpolates linearly in screen space like hardware RDP. Perspective UV
// division is carried explicitly in screen-linear `(s/w, t/w, 1/w)` and
// recovered in `fs_host`.

struct RasterParams {
    resolution_x: f32,
    resolution_y: f32,
    screen_scale_x: f32,
    screen_scale_y: f32,
    screen_offset_x: f32,
    screen_offset_y: f32,
    is_rect: u32,
    reserved_1: f32,
}

@group(0) @binding(0)
var<uniform> raster_params: RasterParams;

struct VertexInput {
    @location(0) position: vec4<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
}

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(linear, centroid) stw: vec3<f32>,
    @location(1) @interpolate(linear, centroid) color: vec4<f32>,
}

@vertex
fn vs_main(input: VertexInput) -> VertexOutput {
    var x = input.position.x;
    var y = input.position.y;
    let z = input.position.z;
    let w = input.position.w;

    if (raster_params.is_rect == 0u) {
        x = (x - raster_params.resolution_x * 0.5) / (raster_params.resolution_x * 0.5);
        y = (y - raster_params.resolution_y * 0.5) / (raster_params.resolution_y * -0.5);
    }

    x = x * raster_params.screen_scale_x + raster_params.screen_offset_x;
    y = y * raster_params.screen_scale_y + raster_params.screen_offset_y;

    let inv_w = select(1.0 / w, 1.0, raster_params.is_rect != 0u);

    var output: VertexOutput;
    output.position = vec4<f32>(x, y, z, 1.0);
    output.stw = vec3<f32>(input.uv * inv_w, inv_w);
    output.color = input.color;
    return output;
}
