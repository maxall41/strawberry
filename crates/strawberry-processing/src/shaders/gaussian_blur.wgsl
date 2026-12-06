struct GaussianBlurUniforms {
    width: u32,
    height: u32,
    radius: u32,
    _padding: u32,
}

@group(0) @binding(0) var<uniform> uniforms: GaussianBlurUniforms;
// Weights for offsets 0..=radius; each nonzero offset applies to both sides.
@group(0) @binding(1) var<storage, read> weights: array<f32>;
@group(0) @binding(2) var<storage, read> input_buffer: array<u32>;
// Unquantised so that the result is rounded to 8 bits only once.
@group(0) @binding(3) var<storage, read_write> horizontal_buffer: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> output_buffer: array<u32>;

// All four bytes are converted alike, so BGRA order passes through unchanged.
fn unpack_pixel(packed: u32) -> vec4<f32> {
    return vec4<f32>(
        f32(packed & 0xFFu),
        f32((packed >> 8u) & 0xFFu),
        f32((packed >> 16u) & 0xFFu),
        f32((packed >> 24u) & 0xFFu),
    ) / 255.0;
}

fn pack_pixel(color: vec4<f32>) -> u32 {
    // Adding 0.5 before the truncating conversion rounds halves up; plain truncation would turn
    // 254.99998 into 254.
    let bytes = vec4<u32>(clamp(color * 255.0 + 0.5, vec4<f32>(0.0), vec4<f32>(255.0)));
    return bytes.x | (bytes.y << 8u) | (bytes.z << 16u) | (bytes.w << 24u);
}

@compute @workgroup_size(8, 8)
fn blur_horizontal(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (global_id.x >= uniforms.width || global_id.y >= uniforms.height) {
        return;
    }

    let x = i32(global_id.x);
    let last_x = i32(uniforms.width) - 1;
    let row_start = global_id.y * uniforms.width;
    let index = row_start + global_id.x;

    var sum = weights[0] * unpack_pixel(input_buffer[index]);
    for (var offset = 1; offset <= i32(uniforms.radius); offset++) {
        let left = unpack_pixel(input_buffer[row_start + u32(max(x - offset, 0))]);
        let right = unpack_pixel(input_buffer[row_start + u32(min(x + offset, last_x))]);
        sum += weights[offset] * (left + right);
    }
    horizontal_buffer[index] = sum;
}

@compute @workgroup_size(8, 8)
fn blur_vertical(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (global_id.x >= uniforms.width || global_id.y >= uniforms.height) {
        return;
    }

    let y = i32(global_id.y);
    let last_y = i32(uniforms.height) - 1;
    let index = global_id.y * uniforms.width + global_id.x;

    var sum = weights[0] * horizontal_buffer[index];
    for (var offset = 1; offset <= i32(uniforms.radius); offset++) {
        let above = horizontal_buffer[u32(max(y - offset, 0)) * uniforms.width + global_id.x];
        let below = horizontal_buffer[u32(min(y + offset, last_y)) * uniforms.width + global_id.x];
        sum += weights[offset] * (above + below);
    }

    sum.a = unpack_pixel(input_buffer[index]).a;
    output_buffer[index] = pack_pixel(sum);
}
