struct MorphologyUniforms {
    width: u32,
    height: u32,
    row_radius: u32,
    column_radius: u32,
}

// A pixel and the luminance it is ranked by, carried together so luminance is computed only
// once, when a pixel is first read.
struct Candidate {
    luma: f32,
    pixel: u32,
}

// Specialises a step to keep the darkest pixel of each neighbourhood instead of the brightest.
override ERODE: bool;

// Must match ROW_SEGMENT in morphology.rs, which sizes the row-pass dispatch.
const ROW_SEGMENT: u32 = 256u;

@group(0) @binding(0) var<uniform> uniforms: MorphologyUniforms;
@group(0) @binding(1) var<storage, read> source: array<u32>;
@group(0) @binding(2) var<storage, read_write> row_extrema: array<Candidate>;
@group(0) @binding(3) var<storage, read_write> output_buffer: array<u32>;

var<workgroup> row_window: array<Candidate, ROW_SEGMENT>;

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

// Return the luminance a neighbour must beat to be selected at all.
fn get_initial_luma() -> f32 {
    return select(0.0, 1.0, ERODE);
}

// Check whether a luminance beats the best so far; the strict comparison keeps the earlier
// pixel on ties.
fn beats(luma: f32, best: f32) -> bool {
    return select(luma > best, luma < best, ERODE);
}

// Select, for every pixel, the first extremum of its row neighbourhood. Each workgroup covers
// ROW_SEGMENT pixels and stages their combined neighbourhood through shared memory one segment
// at a time, so each sample's luminance is computed once rather than once per neighbour.
//
// Rows beyond the most workgroups a dispatch has along Y continue along Z.
@compute @workgroup_size(256)
fn select_row_extrema(
    @builtin(workgroup_id) group: vec3<u32>,
    @builtin(num_workgroups) groups: vec3<u32>,
    @builtin(local_invocation_index) lane: u32,
) {
    let row = group.z * groups.y + group.y;
    if (row >= uniforms.height) {
        return;
    }
    let width = i32(uniforms.width);
    let radius = i32(uniforms.row_radius);
    let row_start = i32(row) * width;
    let segment_start = i32(group.x * ROW_SEGMENT);
    let segment = i32(ROW_SEGMENT);
    // Taps index the segment's neighbourhood, which starts `radius` pixels before the segment.
    let first_tap = i32(lane);
    let last_tap = first_tap + 2 * radius;
    let tap_count = segment + 2 * radius;

    var best = Candidate(get_initial_luma(), 0u);
    for (var stage_start = 0; stage_start < tap_count; stage_start += segment) {
        let sample_x = clamp(segment_start - radius + stage_start + first_tap, 0, width - 1);
        let pixel = source[row_start + sample_x];
        row_window[lane] = Candidate(luminance(unpack_bgra8(pixel).rgb), pixel);
        workgroupBarrier();
        let stage_end = min(last_tap, stage_start + segment - 1);
        for (var tap = max(first_tap, stage_start); tap <= stage_end; tap++) {
            let candidate = row_window[tap - stage_start];
            if (beats(candidate.luma, best.luma)) {
                best = candidate;
            }
        }
        workgroupBarrier();
    }

    let x = segment_start + first_tap;
    if (x < width) {
        row_extrema[row_start + x] = best;
    }
}

// Select, for every pixel, the first extremum among the row extrema above and below it. Taking
// the first row that holds the neighbourhood's extremum, then the first pixel within that row,
// finds the same pixel as a raster-order scan of the whole square.
//
// Each invocation handles one column and one block of `2 * radius + 1` output rows (van Herk /
// Gil-Werman): every window in the block is a suffix of the block's own window positions
// followed by a prefix of the next block's. Joining an earlier and a later range's winners keeps
// the later one only when it strictly beats the earlier, so the join is associative and still
// yields the first extremum.
//
// As in the row pass, blocks beyond the most workgroups a dispatch has along Y continue along Z.
@compute @workgroup_size(64)
fn select_column_extrema(
    @builtin(global_invocation_id) global_id: vec3<u32>,
    @builtin(num_workgroups) groups: vec3<u32>,
) {
    let width = i32(uniforms.width);
    let height = i32(uniforms.height);
    let radius = i32(uniforms.column_radius);
    let window = 2 * radius + 1;
    let x = i32(global_id.x);
    let block_start = i32(global_id.z * groups.y + global_id.y) * window;
    if (x >= width || block_start >= height) {
        return;
    }
    let block_end = min(block_start + window, height);

    // Window position p samples row p - radius, so output row y covers positions y to
    // y + 2 * radius. Suffix winners are parked as row indices in the output until it is written.
    let last = block_start + window - 1;
    var suffix_row = clamp(last - radius, 0, height - 1);
    var suffix = row_extrema[suffix_row * width + x];
    for (var p = last; p >= block_start; p--) {
        let row = clamp(p - radius, 0, height - 1);
        let candidate = row_extrema[row * width + x];
        if (!beats(suffix.luma, candidate.luma)) {
            suffix = candidate;
            suffix_row = row;
        }
        if (p < block_end) {
            output_buffer[p * width + x] = u32(suffix_row);
        }
    }

    var prefix = Candidate(get_initial_luma(), 0u);
    for (var y = block_start; y < block_end; y++) {
        let index = y * width + x;
        var best = row_extrema[i32(output_buffer[index]) * width + x];
        if (beats(prefix.luma, best.luma)) {
            best = prefix;
        }
        var pixel = source[index];
        if (beats(best.luma, get_initial_luma())) {
            pixel = best.pixel;
        }
        // Fast-math compilation need not make this round trip the identity, so outputs keep it.
        output_buffer[index] = pack_bgra8(unpack_bgra8(pixel));

        let candidate = row_extrema[clamp(y + radius + 1, 0, height - 1) * width + x];
        if (beats(candidate.luma, prefix.luma)) {
            prefix = candidate;
        }
    }
}
