
fn coverage_fragment_fn(
    pixel_count: u32,
    memory_count: u32,
    image_read_enabled: u32,
    force_blend: u32,
    antialias_enabled: u32,
    coverage_destination: u32,
    coverage_times_alpha: u32,
    alpha_coverage_select: u32,
    fragment_alpha: u32,
) -> CoverageFragmentResult {
    let image_read = image_read_enabled != 0u;
    let force_blend_on = force_blend != 0u;
    let antialias = antialias_enabled != 0u;

    // paraLLEl-RDP forces memory coverage to full when IM_RD is clear
    // (`decode_memory_color`); every other rule is the same.
    let memory = select(COVERAGE_FULL, memory_count, image_read);
    let sum = pixel_count + memory;
    let wraps = sum > COVERAGE_FULL;
    let blend_enabled = force_blend_on || (antialias && !wraps);

    var destination: u32 = pixel_count;
    if (coverage_destination == CVG_DST_CLAMP) {
        if (blend_enabled) {
            destination = min(sum, COVERAGE_FULL);
        }
    } else if (coverage_destination == CVG_DST_WRAP) {
        destination = select(sum, sum - COVERAGE_FULL, wraps);
    } else if (coverage_destination == CVG_DST_FULL) {
        destination = COVERAGE_FULL;
    } else {
        // CVG_DST_SAVE
        destination = memory;
    }

    var adjusted_coverage = destination;
    if (coverage_times_alpha != 0u) {
        adjusted_coverage = coverage_times_alpha_value(destination, fragment_alpha);
    }
    var adjusted_alpha = fragment_alpha;
    if (alpha_coverage_select != 0u) {
        adjusted_alpha = coverage_alpha(adjusted_coverage);
    }

    var result: CoverageFragmentResult;
    result.destination_count = destination;
    result.wraps = select(0u, 1u, wraps);
    result.blend_enabled = select(0u, 1u, blend_enabled);
    result.adjusted_alpha = adjusted_alpha;
    result.adjusted_coverage_count = adjusted_coverage;
    return result;
}
