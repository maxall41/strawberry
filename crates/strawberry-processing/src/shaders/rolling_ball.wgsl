struct RollingBallUniforms {
    width: u32,
    height: u32,
    ball_radius: u32,
    padding: u32,
}

@group(0) @binding(0) var<uniform> uniforms: RollingBallUniforms;
@group(0) @binding(1) var<storage, read_write> output_buffer: array<u32>;
@group(0) @binding(2) var<storage, read> input_buffer: array<u32>;
@group(0) @binding(3) var<storage, read_write> eroded_buffer: array<f32>;
// Ball heights in 8-bit intensity units for offsets (dx, dy) >= 0, row-major
// with ball_radius + 1 columns.
@group(0) @binding(4) var<storage, read_write> ball_heights: array<f32>;
// The largest dx inside the ball for each dy >= 0.
@group(0) @binding(5) var<storage, read> row_half_widths: array<i32>;

const INV_255: f32 = 1.0 / 255.0;
// Luminance weights for 8-bit levels, rounded as Metal's fast math folds
// `luminance(unpack_bgra8(p).rgb)`: each weight times the rounded 1/255.
const LUMA_RED: f32 = 0.299f * INV_255;
const LUMA_GREEN: f32 = 0.587f * INV_255;
const LUMA_BLUE: f32 = 0.114f * INV_255;

// Buffer offsets of rows y - dy and y + dy, clamped to the image.
struct MirroredRows {
    upper: i32,
    lower: i32,
}

fn unpack_bgra8(packed: u32) -> vec4<f32> {
    let b = f32((packed >> 0u) & 0xFFu) / 255.0;
    let g = f32((packed >> 8u) & 0xFFu) / 255.0;
    let r = f32((packed >> 16u) & 0xFFu) / 255.0;
    let a = f32((packed >> 24u) & 0xFFu) / 255.0;
    return vec4<f32>(r, g, b, a);
}

fn pack_bgra8(color: vec4<f32>) -> u32 {
    let r = u32(clamp(color.r * 255.0, 0.0, 255.0));
    let g = u32(clamp(color.g * 255.0, 0.0, 255.0));
    let b = u32(clamp(color.b * 255.0, 0.0, 255.0));
    let a = u32(clamp(color.a * 255.0, 0.0, 255.0));
    return b | (g << 8u) | (r << 16u) | (a << 24u);
}

fn luminance(color: vec3<f32>) -> f32 {
    return 0.299 * color.r + 0.587 * color.g + 0.114 * color.b;
}

// Metal's fast math compiles `luminance(unpack_bgra8(p).rgb) - height` into
// this fused chain, which subtracts the height before adding any channel.
// Spelling it out keeps erosion bit-identical to that expression, and is why
// erosion can't read a precomputed luminance plane.
fn luminance_minus_height(packed: u32, height: f32) -> f32 {
    let b = f32((packed >> 0u) & 0xFFu);
    let g = f32((packed >> 8u) & 0xFFu);
    let r = f32((packed >> 16u) & 0xFFu);
    return fma(r, LUMA_RED, fma(g, LUMA_GREEN, fma(b, LUMA_BLUE, -height)));
}

fn get_mirrored_rows(y: i32, dy: i32) -> MirroredRows {
    let width = i32(uniforms.width);
    return MirroredRows(max(y - dy, 0) * width, min(y + dy, i32(uniforms.height) - 1) * width);
}

// Upper hemisphere in 8-bit intensity units. Together, erosion by this surface
// followed by dilation implements a non-flat spherical morphological opening:
// the envelope traced by a ball rolling under the image intensity surface.
fn ball_height(dx: i32, dy: i32, radius: i32) -> f32 {
    let fx = f32(dx);
    let fy = f32(dy);
    let fr = f32(radius);
    return sqrt(max(0.0, fr * fr - fx * fx - fy * fy));
}

// The four taps at (x ± dx, y ± dy) share one ball height. Taps on the axes
// are visited twice, which min and max ignore.
fn erode_quadrants(rows: MirroredRows, x: i32, dx: i32, heights_start: i32) -> vec4<f32> {
    let height = ball_heights[heights_start + dx] * INV_255;
    let left = max(x - dx, 0);
    let right = min(x + dx, i32(uniforms.width) - 1);
    return vec4<f32>(
        luminance_minus_height(input_buffer[rows.upper + left], height),
        luminance_minus_height(input_buffer[rows.upper + right], height),
        luminance_minus_height(input_buffer[rows.lower + left], height),
        luminance_minus_height(input_buffer[rows.lower + right], height),
    );
}

// The fused multiply-add matches how fast math compiles `eroded + height / 255.0`.
fn dilate_quadrants(rows: MirroredRows, x: i32, dx: i32, heights_start: i32) -> vec4<f32> {
    let height = ball_heights[heights_start + dx];
    let left = max(x - dx, 0);
    let right = min(x + dx, i32(uniforms.width) - 1);
    let eroded = vec4<f32>(
        eroded_buffer[rows.upper + left],
        eroded_buffer[rows.upper + right],
        eroded_buffer[rows.lower + left],
        eroded_buffer[rows.lower + right],
    );
    return fma(vec4<f32>(height), vec4<f32>(INV_255), eroded);
}

@compute @workgroup_size(8, 8)
fn ball_heights_pass(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let radius = i32(uniforms.ball_radius);
    let dx = i32(global_id.x);
    let dy = i32(global_id.y);
    if (dx > radius || dy > radius) {
        return;
    }
    ball_heights[dy * (radius + 1) + dx] = ball_height(dx, dy, radius);
}

@compute @workgroup_size(8, 8)
fn erosion_pass(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let x = i32(global_id.x);
    let y = i32(global_id.y);
    let width = i32(uniforms.width);

    if (x >= width || y >= i32(uniforms.height)) {
        return;
    }

    let radius = i32(uniforms.ball_radius);
    var eroded = vec4<f32>(1.0);
    for (var dy = 0; dy <= radius; dy++) {
        let rows = get_mirrored_rows(y, dy);
        let heights_start = dy * (radius + 1);
        let half_width = row_half_widths[dy];
        var dx = 0;
        // Loop overhead costs more than the taps, so unroll four columns.
        for (; dx + 3 <= half_width; dx += 4) {
            eroded = min(eroded, erode_quadrants(rows, x, dx, heights_start));
            eroded = min(eroded, erode_quadrants(rows, x, dx + 1, heights_start));
            eroded = min(eroded, erode_quadrants(rows, x, dx + 2, heights_start));
            eroded = min(eroded, erode_quadrants(rows, x, dx + 3, heights_start));
        }
        for (; dx <= half_width; dx++) {
            eroded = min(eroded, erode_quadrants(rows, x, dx, heights_start));
        }
    }

    eroded_buffer[y * width + x] = min(min(eroded.x, eroded.y), min(eroded.z, eroded.w));
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    let x = i32(global_id.x);
    let y = i32(global_id.y);
    let width = i32(uniforms.width);

    if (x >= width || y >= i32(uniforms.height)) {
        return;
    }

    let index = y * width + x;
    let original_pixel = unpack_bgra8(input_buffer[index]);
    let original_luma = luminance(original_pixel.rgb);
    let radius = i32(uniforms.ball_radius);

    var background_luma = original_luma;
    if (radius > 0) {
        var ball_top = vec4<f32>(-1.0);
        for (var dy = 0; dy <= radius; dy++) {
            let rows = get_mirrored_rows(y, dy);
            let heights_start = dy * (radius + 1);
            let half_width = row_half_widths[dy];
            var dx = 0;
            for (; dx + 3 <= half_width; dx += 4) {
                ball_top = max(ball_top, dilate_quadrants(rows, x, dx, heights_start));
                ball_top = max(ball_top, dilate_quadrants(rows, x, dx + 1, heights_start));
                ball_top = max(ball_top, dilate_quadrants(rows, x, dx + 2, heights_start));
                ball_top = max(ball_top, dilate_quadrants(rows, x, dx + 3, heights_start));
            }
            for (; dx <= half_width; dx++) {
                ball_top = max(ball_top, dilate_quadrants(rows, x, dx, heights_start));
            }
        }
        background_luma = clamp(max(max(ball_top.x, ball_top.y), max(ball_top.z, ball_top.w)), 0.0, 1.0);
    }

    let corrected_luma = max(0.0, original_luma - background_luma);
    var output_pixel = vec4<f32>(0.0, 0.0, 0.0, original_pixel.a);
    if (original_luma > 0.001) {
        let scale_factor = corrected_luma / original_luma;
        output_pixel = vec4<f32>(original_pixel.rgb * scale_factor, original_pixel.a);
    }

    output_buffer[index] = pack_bgra8(clamp(output_pixel, vec4<f32>(0.0), vec4<f32>(1.0)));
}
