struct ProjectionUniforms {
    width: u32,
    height: u32,
    method: u32,
    slice_index: u32,
    slice_count: u32,
}

@group(0) @binding(0) var<uniform> uniforms: ProjectionUniforms;
@group(0) @binding(1) var<storage, read> input: array<u32>;
@group(0) @binding(2) var<storage, read_write> output: array<u32>;
@group(0) @binding(3) var<storage, read_write> accumulator: array<u32>;

const SOBEL: u32 = 0u;
const AVERAGE: u32 = 1u;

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

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if id.x >= uniforms.width || id.y >= uniforms.height {
        return;
    }

    let index = id.y * uniforms.width + id.x;
    let pixel = input[index];
    if uniforms.method == SOBEL {
        let score = sobel_magnitude(i32(id.x), i32(id.y));
        if uniforms.slice_index == 0u || score > bitcast<f32>(accumulator[index]) {
            accumulator[index] = bitcast<u32>(score);
            output[index] = pixel;
        }
    } else if uniforms.method == AVERAGE {
        let base = index * 4u;
        let unpacked = unpack_pixel(pixel);
        let sum = vec4<u32>(
            accumulator[base] + unpacked.x,
            accumulator[base + 1u] + unpacked.y,
            accumulator[base + 2u] + unpacked.z,
            accumulator[base + 3u] + unpacked.w,
        );
        accumulator[base] = sum.x;
        accumulator[base + 1u] = sum.y;
        accumulator[base + 2u] = sum.z;
        accumulator[base + 3u] = sum.w;
        if uniforms.slice_index + 1u == uniforms.slice_count {
            let count = uniforms.slice_count;
            output[index] = pack_pixel((sum + vec4<u32>(count / 2u)) / vec4<u32>(count));
        }
    } else {
        output[index] = pack_pixel(max(unpack_pixel(output[index]), unpack_pixel(pixel)));
    }
}
