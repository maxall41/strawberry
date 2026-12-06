struct ProjectionUniforms {
    width: u32,
    height: u32,
    slice_index: u32,
    slice_count: u32,
}

@group(0) @binding(0) var<uniform> uniforms: ProjectionUniforms;
@group(0) @binding(1) var<storage, read> input: array<u32>;
@group(0) @binding(2) var<storage, read_write> output: array<u32>;
// Only the Sobel and average entry points bind an accumulator, never both.
@group(0) @binding(3) var<storage, read_write> best_scores: array<f32>;
@group(0) @binding(3) var<storage, read_write> channel_sums: array<vec4<u32>>;

// Read or write a packed BGRA pixel without changing the byte order.
fn unpack_pixel(pixel: u32) -> vec4<u32> {
    return (vec4<u32>(pixel) >> vec4<u32>(0u, 8u, 16u, 24u)) & vec4<u32>(255u);
}

fn pack_pixel(pixel: vec4<u32>) -> u32 {
    return pixel.x | (pixel.y << 8u) | (pixel.z << 16u) | (pixel.w << 24u);
}

// Supply the shared Sobel kernel with luminance in fixed-point units. Flat regions
// then have exactly zero gradient across slices of different brightness.
fn sample_luminance(x: i32, y: i32) -> f32 {
    let sx = u32(clamp(x, 0, i32(uniforms.width) - 1));
    let sy = u32(clamp(y, 0, i32(uniforms.height) - 1));
    let pixel = unpack_pixel(input[sy * uniforms.width + sx]);
    return f32(114u * pixel.x + 587u * pixel.y + 299u * pixel.z);
}

// Keep the pixel from whichever slice has the strongest Sobel gradient magnitude.
@compute @workgroup_size(8, 8)
fn project_sobel(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= uniforms.width || id.y >= uniforms.height {
        return;
    }

    let index = id.y * uniforms.width + id.x;
    let score = sobel_magnitude(i32(id.x), i32(id.y));
    if uniforms.slice_index == 0u || score > best_scores[index] {
        best_scores[index] = score;
        output[index] = input[index];
    }
}

// Sum BGRA channels across slices in u32 and write the rounded mean on the final slice.
@compute @workgroup_size(8, 8)
fn project_average(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= uniforms.width || id.y >= uniforms.height {
        return;
    }

    let index = id.y * uniforms.width + id.x;
    var sum = unpack_pixel(input[index]);
    if uniforms.slice_index > 0u {
        sum += channel_sums[index];
    }
    if uniforms.slice_index + 1u == uniforms.slice_count {
        let count = uniforms.slice_count;
        output[index] = pack_pixel((sum + vec4<u32>(count / 2u)) / vec4<u32>(count));
    } else {
        channel_sums[index] = sum;
    }
}

// Keep the per-channel maximum intensity across slices without an accumulator buffer.
@compute @workgroup_size(8, 8)
fn project_max(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= uniforms.width || id.y >= uniforms.height {
        return;
    }

    let index = id.y * uniforms.width + id.x;
    let pixel = input[index];
    if uniforms.slice_index == 0u {
        output[index] = pixel;
    } else {
        output[index] = pack_pixel(max(unpack_pixel(output[index]), unpack_pixel(pixel)));
    }
}
