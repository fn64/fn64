// Reduce the multisampled `tmem_sample.wgsl` status attachment to the first
// non-OK pixel in row-major order: (index << 8) | status, or 0xffffffff when
// every pixel is OK. A pixel's status is the largest code among its samples,
// matching the attachment's Max blend. The host bounds the target below 2^24
// pixels so the packed index cannot overflow, and its minimum names the same
// pixel a row-major CPU scan of the full attachment finds first.

@group(0) @binding(0) var status_attachment: texture_multisampled_2d<f32>;
@group(0) @binding(1) var<storage, read_write> first_failure: atomic<u32>;

@compute @workgroup_size(8, 8)
fn reduce_status(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(status_attachment);
    if id.x >= size.x || id.y >= size.y {
        return;
    }
    var code = 0u;
    for (var i = 0u; i < textureNumSamples(status_attachment); i++) {
        code = max(code, u32(round(textureLoad(status_attachment, id.xy, i).r * 255.0)));
    }
    if code != 0u {
        atomicMin(&first_failure, ((id.y * size.x + id.x) << 8u) | code);
    }
}
