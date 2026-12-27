// Integer port of `production/presentation_geometry/detail.rs`'s CPU
// `raster::<S>`. One invocation owns one native VI pixel and writes its whole
// SxS output block, so no two invocations touch the same output texel.
//
// Every value is an exact 8-bit channel carried in i32. The geometry texture
// and the output storage texture are Rgba8Unorm, whose k/255 encodings are
// exact under round(v * 255) in both directions. `xs`/`ys` are the CPU's i64
// `Axis::samples()` tables, narrowed to u32 on the host.

struct ComposeParams {
    width: u32,
    height: u32,
    scale: u32,
    // Bits 1..12 and 12..23: the native columns outside the VI's horizontal
    // guard bands, half open. Bit 23: partial CPU overlay mask active.
    output: u32,
}

@group(0) @binding(0) var<uniform> params: ComposeParams;
// Tightly packed native post-VI RGBA8888, one little-endian word per pixel.
@group(0) @binding(1) var<storage, read> native_field: array<u32>;
@group(0) @binding(2) var<storage, read> axis_x: array<u32>;
@group(0) @binding(3) var<storage, read> axis_y: array<u32>;
@group(0) @binding(4) var geometry: texture_2d<f32>;
@group(0) @binding(5) var composed: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(6) var<storage, read> cpu_overlay_mask: array<u32>;

const MATERIAL_TOLERANCE: i32 = 16;
const FILTERED_MATERIAL_TOLERANCE: i32 = 32;
const MIN_EDGE_CONTRAST: i32 = 33;
const HAS_CPU_OVERLAY: u32 = 1u << 23u;

fn unpack_rgba8(word: u32) -> vec4<i32> {
    return vec4<i32>(
        i32(word & 0xffu),
        i32((word >> 8u) & 0xffu),
        i32((word >> 16u) & 0xffu),
        i32(word >> 24u),
    );
}

fn native_at(x: u32, y: u32) -> vec4<i32> {
    return unpack_rgba8(native_field[y * params.width + x]);
}

fn geometry_at(x: u32, y: u32) -> vec4<i32> {
    return vec4<i32>(round(textureLoad(geometry, vec2<u32>(x, y), 0) * 255.0));
}

fn rgb_distance(a: vec4<i32>, b: vec4<i32>) -> i32 {
    let d = abs(a.xyz - b.xyz);
    return max(max(d.x, d.y), d.z);
}

// Rust `i32::div_euclid` for a positive divisor.
fn floor_div(numerator: i32, divisor: i32) -> i32 {
    var quotient = numerator / divisor;
    if numerator % divisor != 0 && numerator < 0 {
        quotient -= 1;
    }
    return quotient;
}

// Rust `as u8` keeps the low eight bits of the two's-complement value.
fn store_rgba8(x: u32, y: u32, color: vec4<i32>) {
    let bytes = bitcast<vec4<u32>>(color) & vec4<u32>(0xffu);
    textureStore(composed, vec2<u32>(x, y), vec4<f32>(bytes) / 255.0);
}

fn matches_material_mix(base: vec4<i32>, left: vec4<i32>, right: vec4<i32>, axis: u32) -> bool {
    let span = right[axis] - left[axis];
    if span <= 0 {
        return false;
    }
    let t = clamp(base[axis] - left[axis], 0, span);
    for (var c = 0u; c < 3u; c++) {
        let interp = (span - t) * left[c] + t * right[c];
        if abs(span * base[c] - interp) > span * MATERIAL_TOLERANCE {
            return false;
        }
    }
    return true;
}

// Rust `segment_mix`: the color on segment a..b nearest `pixel`, t in 1/256
// steps. Every operand is non-negative where `/` truncates, and `>>` on i32 is
// arithmetic, so both round exactly as the CPU reference does.
fn segment_mix(pixel: vec4<i32>, a: vec4<i32>, b: vec4<i32>) -> vec4<i32> {
    let edge = b.xyz - a.xyz;
    let denom = dot(edge, edge);
    let along = dot(pixel.xyz - a.xyz, edge);
    let t = (clamp(along, 0, denom) * 256 + denom / 2) / denom;
    return vec4<i32>(a.xyz + ((edge * t + vec3<i32>(128)) >> vec3<u32>(8u)), a.w);
}

@compute @workgroup_size(8, 8)
fn compose_detail(@builtin(global_invocation_id) id: vec3<u32>) {
    let w = params.width;
    let h = params.height;
    let s = params.scale;
    let x = id.x;
    let y = id.y;
    if x >= w || y >= h {
        return;
    }
    let base = native_at(x, y);
    if x < ((params.output >> 1u) & 0x7ffu) || x >= ((params.output >> 12u) & 0x7ffu) {
        for (var dy = 0u; dy < s; dy++) {
            for (var dx = 0u; dx < s; dx++) {
                store_rgba8(x * s + dx, y * s + dy, vec4<i32>(0, 0, 0, base.w));
            }
        }
        return;
    }
    let native_idx = y * w + x;
    if (params.output & HAS_CPU_OVERLAY) != 0u
        && (cpu_overlay_mask[native_idx >> 5u] & (1u << (native_idx & 31u))) != 0u {
        for (var dy = 0u; dy < s; dy++) {
            for (var dx = 0u; dx < s; dx++) {
                store_rgba8(x * s + dx, y * s + dy, base);
            }
        }
        return;
    }
    var low = base;
    var high = base;
    var palette: array<vec4<i32>, 9>;
    var used = 0u;
    let x0 = select(x - 1u, 0u, x == 0u);
    let x1 = min(x + 1u, w - 1u);
    let y0 = select(y - 1u, 0u, y == 0u);
    let y1 = min(y + 1u, h - 1u);
    // The CPU walks previous/current/next rows even when a border row repeats.
    let rows = array<u32, 3>(y0, y, y1);
    for (var r = 0u; r < 3u; r++) {
        for (var nx = x0; nx <= x1; nx++) {
            let p = native_at(nx, rows[r]);
            // The CPU keeps each distinct RGB once, in scan order.
            var seen = false;
            for (var j = 0u; j < used; j++) {
                if all(palette[j].xyz == p.xyz) {
                    seen = true;
                }
            }
            if !seen {
                palette[used] = p;
                used += 1u;
            }
            low = vec4<i32>(min(low.xyz, p.xyz), low.w);
            high = vec4<i32>(max(high.xyz, p.xyz), high.w);
        }
    }
    let ox = x * s;
    let oy = y * s;
    if all(low.xyz == high.xyz) {
        for (var dy = 0u; dy < s; dy++) {
            for (var dx = 0u; dx < s; dx++) {
                store_rgba8(ox + dx, oy + dy, base);
            }
        }
        return;
    }
    var samples: array<vec4<i32>, 16>;
    var sum = vec3<i32>(0);
    var lo = vec3<i32>(255);
    var hi = vec3<i32>(0);
    for (var dy = 0u; dy < s; dy++) {
        let gy = axis_y[y * s + dy];
        for (var dx = 0u; dx < s; dx++) {
            let p = geometry_at(axis_x[x * s + dx], gy);
            samples[dy * s + dx] = p;
            sum += p.xyz;
            lo = min(lo, p.xyz);
            hi = max(hi, p.xyz);
        }
    }
    let n = s * s;
    if rgb_distance(high, low) >= MIN_EDGE_CONTRAST {
        var guide_agrees = false;
        for (var i = 0u; i < n; i++) {
            if rgb_distance(samples[i], base) <= MATERIAL_TOLERANCE {
                guide_agrees = true;
                break;
            }
        }
        if !guide_agrees {
            // Rust `max_by_key` keeps the last maximal channel.
            let spread = high.xyz - low.xyz;
            var axis = 0u;
            var widest = spread.x;
            if spread.y >= widest {
                axis = 1u;
                widest = spread.y;
            }
            if spread.z >= widest {
                axis = 2u;
            }
            var left = samples[0];
            var right = left;
            for (var ny = y0; ny <= y1; ny++) {
                let gy = axis_y[ny * s + s / 2u];
                for (var nx = x0; nx <= x1; nx++) {
                    let p = geometry_at(axis_x[nx * s + s / 2u], gy);
                    if p[axis] < left[axis] {
                        left = p;
                    }
                    if p[axis] > right[axis] {
                        right = p;
                    }
                }
            }
            guide_agrees = matches_material_mix(base, left, right, axis);
        }
        // Rust `on_sample_segment`.
        for (var i = 0u; i < n && !guide_agrees; i++) {
            for (var j = i + 1u; j < n && !guide_agrees; j++) {
                let a = samples[i];
                let b = samples[j];
                if any(a.xyz != b.xyz)
                    && rgb_distance(base, segment_mix(base, a, b)) <= MATERIAL_TOLERANCE {
                    guide_agrees = true;
                }
            }
        }
        if guide_agrees {
            var mapped: array<vec4<i32>, 16>;
            var within = true;
            for (var i = 0u; i < n; i++) {
                let pixel = samples[i];
                var best = base;
                var distance = rgb_distance(pixel, base);
                for (var j = 0u; j < used; j++) {
                    if distance == 0 {
                        break;
                    }
                    let candidate = palette[j];
                    let d = rgb_distance(pixel, candidate);
                    if d < distance {
                        best = candidate;
                        distance = d;
                    }
                }
                for (var a = 0u; a < used && distance != 0; a++) {
                    for (var b = a + 1u; b < used && distance != 0; b++) {
                        let mix = segment_mix(pixel, palette[a], palette[b]);
                        let d = rgb_distance(pixel, mix);
                        if d < distance {
                            best = mix;
                            distance = d;
                        }
                    }
                }
                if distance > FILTERED_MATERIAL_TOLERANCE {
                    within = false;
                    break;
                }
                mapped[i] = vec4<i32>(best.xyz, base.w);
            }
            if within {
                for (var dy = 0u; dy < s; dy++) {
                    for (var dx = 0u; dx < s; dx++) {
                        store_rgba8(ox + dx, oy + dy, mapped[dy * s + dx]);
                    }
                }
                return;
            }
        }
    }
    let count = i32(n);
    var gain = vec3<i32>(256);
    for (var c = 0u; c < 3u; c++) {
        let below = sum[c] - lo[c] * count;
        let above = hi[c] * count - sum[c];
        let room_lo = (base[c] - low[c]) * count;
        let room_hi = (high[c] - base[c]) * count;
        if below > room_lo {
            gain[c] = 256 * room_lo / below;
        }
        if above > room_hi {
            gain[c] = min(gain[c], 256 * room_hi / above);
        }
    }
    for (var dy = 0u; dy < s; dy++) {
        for (var dx = 0u; dx < s; dx++) {
            let sample = samples[dy * s + dx];
            var out = base;
            for (var c = 0u; c < 3u; c++) {
                let value = (sample[c] * count - sum[c]) * gain[c];
                out[c] = base[c] + floor_div(value + count * 128, count * 256);
            }
            store_rgba8(ox + dx, oy + dy, out);
        }
    }
}
