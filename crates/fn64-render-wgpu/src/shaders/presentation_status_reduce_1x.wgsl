// Reduce the single-sample (MSAA Off) `tmem_sample.wgsl` status attachment to
// the first non-OK pixel in row-major order: (index << 8) | status, or
// 0xffffffff when every pixel is OK. Matches `presentation_status_reduce.wgsl`
// for 1x presentation rasters.

@group(0) @binding(0) var status_attachment: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> first_failure: atomic<u32>;

@compute @workgroup_size(8, 8)
fn reduce_status_1x(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(status_attachment);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    let code = u32(round(textureLoad(status_attachment, id.xy, 0).r * 255.0));
    if code != 0u {
        atomicMin(&first_failure, ((id.y * size.x + id.x) << 8u) | code);
    }
}
