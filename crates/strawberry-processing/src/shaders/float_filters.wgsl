struct Params {
    width: u32,
    height: u32,
    radius: u32,
    channel: u32,
}

@group(0) @binding(0) var<uniform> uniforms: Params;
@group(0) @binding(1) var<storage, read_write> output: array<f32>;
@group(0) @binding(2) var<storage, read> input: array<u32>;
@group(0) @binding(3) var<storage, read> second: array<f32>;
// No entry point binds both, so packing to pixels can reuse the output binding.
@group(0) @binding(1) var<storage, read_write> pixels_output: array<u32>;

fn is_outside(id: vec3<u32>) -> bool {
    return id.x >= uniforms.width || id.y >= uniforms.height;
}

fn pixel_index(id: vec3<u32>) -> u32 {
    return id.y * uniforms.width + id.x;
}

fn sample_luminance(x: i32, y: i32) -> f32 {
    let px = u32(clamp(x, 0, i32(uniforms.width) - 1));
    let py = u32(clamp(y, 0, i32(uniforms.height) - 1));
    return bitcast<f32>(input[py * uniforms.width + px]);
}

@compute @workgroup_size(8, 8)
fn channel(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    let index = pixel_index(id);
    let packed = input[index];
    let b = f32(packed & 255u) / 255.0;
    let g = f32((packed >> 8u) & 255u) / 255.0;
    let r = f32((packed >> 16u) & 255u) / 255.0;
    var value = 0.299 * r + 0.587 * g + 0.114 * b;
    if uniforms.channel == 1u {
        value = r;
    }
    if uniforms.channel == 2u {
        value = g;
    }
    if uniforms.channel == 3u {
        value = b;
    }
    output[index] = value;
}

@compute @workgroup_size(8, 8)
fn gaussian_rows(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    let radius = i32(uniforms.radius);
    var total = 0.0;
    for (var offset = -radius; offset <= radius; offset++) {
        total += second[u32(abs(offset))] * sample_luminance(i32(id.x) + offset, i32(id.y));
    }
    output[pixel_index(id)] = total;
}

@compute @workgroup_size(8, 8)
fn gaussian_columns(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    let radius = i32(uniforms.radius);
    var total = 0.0;
    for (var offset = -radius; offset <= radius; offset++) {
        total += second[u32(abs(offset))] * sample_luminance(i32(id.x), i32(id.y) + offset);
    }
    output[pixel_index(id)] = total;
}

@compute @workgroup_size(8, 8)
fn sobel(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    output[pixel_index(id)] = sobel_magnitude(i32(id.x), i32(id.y));
}

@compute @workgroup_size(8, 8)
fn hessian(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    let index = pixel_index(id);
    let eigenvalues = hessian_eigenvalues(i32(id.x), i32(id.y));
    // Storing .x and .y directly lets Metal's fast math round the eigenvalues differently, by up
    // to an ulp, from a pass computing one eigenvalue; indexing in a loop keeps that rounding.
    for (var plane = 0u; plane < 2u; plane++) {
        output[plane * uniforms.width * uniforms.height + index] = eigenvalues[plane];
    }
}

@compute @workgroup_size(8, 8)
fn difference(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    let index = pixel_index(id);
    output[index] = difference_of_gaussians(bitcast<f32>(input[index]), second[index]);
}

@compute @workgroup_size(8, 8)
fn membrane(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    membrane_projections(id.xy, pixel_index(id));
}

fn membrane_projections(position: vec2<u32>, index: u32) {
    var responses: array<f32, 30>;
    var offset = 0u;
    var sum = 0.0;
    var mean = 0.0;
    var squared_deviations = 0.0;
    for (var angle = 0u; angle < 30u; angle++) {
        let count = u32(second[offset]);
        offset++;
        var response = 0.0;
        for (var sample = 0u; sample < count; sample++) {
            let dx = i32(second[offset]);
            let dy = i32(second[offset + 1u]);
            offset += 2u;
            response += sample_luminance(i32(position.x) + dx, i32(position.y) + dy);
        }
        response /= f32(count);
        sum += response;
        let delta = response - mean;
        mean += delta / f32(angle + 1u);
        squared_deviations += delta * (response - mean);
        var insertion = angle;
        while insertion > 0u {
            if responses[insertion - 1u] <= response {
                break;
            }
            responses[insertion] = responses[insertion - 1u];
            insertion--;
        }
        responses[insertion] = response;
    }
    let stride = uniforms.width * uniforms.height;
    output[index] = sum;
    output[stride + index] = sum / 30.0;
    output[2u * stride + index] = sqrt(max(squared_deviations / 29.0, 0.0));
    output[3u * stride + index] = (responses[14] + responses[15]) * 0.5;
    output[4u * stride + index] = responses[29];
    output[5u * stride + index] = responses[0];
}

// Packs `second` into equal gray channels and keeps the alpha of the pixels in `input`.
@compute @workgroup_size(8, 8)
fn pack_gray(@builtin(global_invocation_id) id: vec3<u32>) {
    if is_outside(id) {
        return;
    }
    let index = pixel_index(id);
    let scaled = clamp(second[index] * 255.0, 0.0, 255.0);
    // Round halves away from zero like Rust's f32::round; WGSL round() rounds them to even, and
    // scaled - whole is exact for non-negative values.
    let whole = trunc(scaled);
    let value = u32(select(whole, whole + 1.0, scaled - whole >= 0.5));
    pixels_output[index] = (input[index] & 0xff000000u) | (value * 0x010101u);
}
