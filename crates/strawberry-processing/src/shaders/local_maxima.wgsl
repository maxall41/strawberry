struct LocalMaximaUniforms {
    width: u32,
    height: u32,
    min_distance: u32,
    exclude_border: u32,
    threshold: f32,
    padding0: f32,
    padding1: f32,
    padding2: f32,
}

// Inclusive sample bounds of a window along one axis.
struct WindowRange {
    first: u32,
    last: u32,
}

const EPSILON: f32 = 0.001;

@group(0) @binding(0) var<uniform> uniforms: LocalMaximaUniforms;
@group(0) @binding(1) var<storage, read_write> output_buffer: array<u32>;
@group(0) @binding(2) var<storage, read> input_buffer: array<u32>;
// Each plane is written by one pass and read by later ones; all passes share one layout.
@group(0) @binding(3) var<storage, read_write> luminance_plane: array<f32>;
@group(0) @binding(4) var<storage, read_write> row_max_plane: array<f32>;

// Convert the pipeline's internal BGRA8 packed u32 to vec4<f32>.
fn unpack_bgra8(packed: u32) -> vec4<f32> {
    let b = f32((packed >> 0u) & 0xFFu) / 255.0;
    let g = f32((packed >> 8u) & 0xFFu) / 255.0;
    let r = f32((packed >> 16u) & 0xFFu) / 255.0;
    let a = f32((packed >> 24u) & 0xFFu) / 255.0;
    return vec4<f32>(r, g, b, a);
}

// Convert vec4<f32> to the pipeline's internal BGRA8 representation.
fn pack_bgra8(color: vec4<f32>) -> u32 {
    let r = u32(clamp(color.r * 255.0, 0.0, 255.0));
    let g = u32(clamp(color.g * 255.0, 0.0, 255.0));
    let b = u32(clamp(color.b * 255.0, 0.0, 255.0));
    let a = u32(clamp(color.a * 255.0, 0.0, 255.0));
    return b | (g << 8u) | (r << 16u) | (a << 24u);
}

// Calculate luminance using standard weights
fn luminance(color: vec3<f32>) -> f32 {
    return 0.299 * color.r + 0.587 * color.g + 0.114 * color.b;
}

// Skip invocations of the last workgroups that fall past the image edge.
fn is_inside_image(global_id: vec3<u32>) -> bool {
    return global_id.x < uniforms.width && global_id.y < uniforms.height;
}

// Cutting the window at the image edge skips out-of-bounds samples. Clamping would turn
// copies of edge pixels into plateau competitors. Unsigned bounds cannot overflow for any
// min_distance.
fn get_window_range(center: u32, extent: u32) -> WindowRange {
    let radius = uniforms.min_distance;
    return WindowRange(center - min(radius, center), center + min(radius, extent - 1u - center));
}

// Check if pixel is within excluded border region
fn is_in_excluded_border(x: i32, y: i32) -> bool {
    if (uniforms.exclude_border == 0u) {
        return false;
    }

    let border_size = i32(uniforms.min_distance);
    let width = i32(uniforms.width);
    let height = i32(uniforms.height);

    return x < border_size || y < border_size ||
           x >= (width - border_size) || y >= (height - border_size);
}

// Zero-valued background is never a peak, even when the configured threshold is 0.
fn is_peak_eligible(x: u32, y: u32, luma: f32) -> bool {
    return luma > 0.0 && luma >= uniforms.threshold && !is_in_excluded_border(i32(x), i32(y));
}

// Finish the separable maximum filter by taking the column maximum of the row maxima.
fn get_window_max(x: u32, y: u32) -> f32 {
    let rows = get_window_range(y, uniforms.height);
    var window_max = row_max_plane[rows.first * uniforms.width + x];
    for (var sample_y = rows.first + 1u; sample_y <= rows.last; sample_y++) {
        window_max = max(window_max, row_max_plane[sample_y * uniforms.width + x]);
    }
    return window_max;
}

// Only eligible pixels may win an equal-height tie, and only those earlier in row-major
// order, so the scan covers the rows above the centre and the pixels left of it.
fn has_earlier_tied_neighbor(x: u32, y: u32, center_luma: f32) -> bool {
    let columns = get_window_range(x, uniforms.width);
    let rows = get_window_range(y, uniforms.height);
    for (var sample_y = rows.first; sample_y <= y; sample_y++) {
        let row_start = sample_y * uniforms.width;
        // A row whose window maximum is far below the centre cannot hold a tie. The margin
        // keeps this skip exact however the tie comparison below is rounded.
        if (row_max_plane[row_start + x] + 2.0 * EPSILON < center_luma) {
            continue;
        }
        let end_x = select(columns.last + 1u, x, sample_y == y);
        for (var sample_x = columns.first; sample_x < end_x; sample_x++) {
            let sample_luma = luminance_plane[row_start + sample_x];
            if (abs(sample_luma - center_luma) <= EPSILON &&
                is_peak_eligible(sample_x, sample_y, sample_luma)) {
                return true;
            }
        }
    }
    return false;
}

// Check if the current pixel is the deterministic winner in its peak neighborhood.
// The coordinate tie-break collapses plateaus and equal-height nearby peaks to one
// marker, so min_distance remains meaningful without a serial suppression pass.
// Brighter neighbors, eligible or not, still suppress the centre through the maximum filter.
fn is_peak_local_maximum(x: u32, y: u32, center_luma: f32) -> bool {
    return is_peak_eligible(x, y, center_luma) &&
        get_window_max(x, y) <= center_luma + EPSILON &&
        !has_earlier_tied_neighbor(x, y, center_luma);
}

// Every window tap reads the same luminance, so compute it once per pixel.
@compute @workgroup_size(8, 8)
fn compute_luminance(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (!is_inside_image(global_id)) {
        return;
    }
    let index = global_id.y * uniforms.width + global_id.x;
    luminance_plane[index] = luminance(unpack_bgra8(input_buffer[index]).rgb);
}

// Take each pixel's maximum along its row, the first pass of the separable maximum filter.
@compute @workgroup_size(8, 8)
fn compute_row_max(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (!is_inside_image(global_id)) {
        return;
    }
    let row_start = global_id.y * uniforms.width;
    let columns = get_window_range(global_id.x, uniforms.width);
    var row_max = luminance_plane[row_start + columns.first];
    for (var x = columns.first + 1u; x <= columns.last; x++) {
        row_max = max(row_max, luminance_plane[row_start + x]);
    }
    row_max_plane[row_start + global_id.x] = row_max;
}

// Mark each local maximum white and every other pixel black, keeping the source alpha.
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) global_id: vec3<u32>) {
    if (!is_inside_image(global_id)) {
        return;
    }
    let index = global_id.y * uniforms.width + global_id.x;
    let is_maximum = is_peak_local_maximum(global_id.x, global_id.y, luminance_plane[index]);
    let marker = select(0.0, 1.0, is_maximum);
    let alpha = unpack_bgra8(input_buffer[index]).a;
    output_buffer[index] = pack_bgra8(vec4<f32>(marker, marker, marker, alpha));
}
