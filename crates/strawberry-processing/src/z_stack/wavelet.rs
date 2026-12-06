use std::sync::Arc;

use anyhow::{Result, anyhow};
use bytemuck::cast_slice;
use image::RgbaImage;
use num_traits::ToPrimitive;
use rayon::prelude::*;

const MAX_SCALES: u32 = 8;
const MIN_COARSE_EXTENT: usize = 4;
const MAX_PADDING_MARGIN: usize = 16;

// Symmetric 6-tap complex Daubechies scaling filter `h = [H0, H1, H2, H2, H1, H0]`
// (Lawton 1993; Lina & Mayrand 1995), normalized so `sum(h) = sqrt(2)`:
//   H0 = sqrt(2) / 64 * (-3 + i * sqrt(15))
//   H1 = sqrt(2) / 64 * ( 5 + i * sqrt(15))
//   H2 = sqrt(2) / 64 * (30 - 2i * sqrt(15))
const H0: Complex = Complex::new(-0.066_291_26, 0.085_581_65);
const H1: Complex = Complex::new(0.110_485_435, 0.085_581_65);
const H2: Complex = Complex::new(0.662_912_6, -0.171_163_3);
const H0_CONJ: Complex = H0.conjugate();
const H1_CONJ: Complex = H1.conjugate();
const H2_CONJ: Complex = H2.conjugate();

/// Complex wavelet sample in single-precision floating point.
#[derive(Debug, Clone, Copy, Default)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    /// Create a complex value from real and imaginary parts.
    const fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }

    /// Create a real-valued complex sample with zero imaginary part.
    const fn from_real(re: f32) -> Self {
        Self { re, im: 0.0 }
    }

    /// Return the complex conjugate of this sample.
    const fn conjugate(self) -> Self {
        Self {
            re: self.re,
            im: -self.im,
        }
    }

    /// Add two complex numbers componentwise.
    const fn add(self, rhs: Self) -> Self {
        Self {
            re: self.re + rhs.re,
            im: self.im + rhs.im,
        }
    }

    /// Subtract two complex numbers componentwise.
    const fn sub(self, rhs: Self) -> Self {
        Self {
            re: self.re - rhs.re,
            im: self.im - rhs.im,
        }
    }

    /// Multiply two complex numbers.
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re.mul_add(rhs.re, -(self.im * rhs.im)),
            im: self.re.mul_add(rhs.im, self.im * rhs.re),
        }
    }

    /// Multiply both components by a real scalar.
    const fn scale(self, factor: f32) -> Self {
        Self {
            re: self.re * factor,
            im: self.im * factor,
        }
    }

    /// Return the squared complex modulus `|z|^2`.
    fn get_modulus_squared(self) -> f32 {
        self.re.mul_add(self.re, self.im * self.im)
    }
}

/// Adaptive BGR weights derived from each color channel's average stack intensity.
#[derive(Debug, Clone, Copy)]
struct ChannelWeights {
    blue: f32,
    green: f32,
    red: f32,
}

impl ChannelWeights {
    const UNIFORM: Self = Self {
        blue: 1.0 / 3.0,
        green: 1.0 / 3.0,
        red: 1.0 / 3.0,
    };

    /// Convert one BGRA pixel to a scalar grayscale value using these adaptive weights.
    fn convert_pixel(self, [b, g, r, _]: [u8; 4]) -> f32 {
        self.red.mul_add(
            f32::from(r),
            self.green.mul_add(f32::from(g), self.blue * f32::from(b)),
        )
    }
}

/// Mirror-padded working dimensions and scale count for the multi-level 2D transform.
#[derive(Debug, Clone, Copy)]
struct PaddedGrid {
    width: usize,
    height: usize,
    padded_width: usize,
    padded_height: usize,
    offset_x: usize,
    offset_y: usize,
    scales: u32,
}

impl PaddedGrid {
    /// Build a mirror-padded grid whose dimensions are divisible by `2^scales`.
    fn build(width: usize, height: usize) -> Result<Self> {
        let scales = choose_scale_count(width, height);
        let step = 1usize
            .checked_shl(scales)
            .ok_or_else(|| anyhow!("Wavelet scale step overflow"))?;
        let half_step = step.checked_div(2).unwrap_or(1);
        let margin_x = half_step.min(MAX_PADDING_MARGIN).min(width);
        let margin_y = half_step.min(MAX_PADDING_MARGIN).min(height);
        let padded_width =
            round_up_multiple(width.saturating_add(margin_x.saturating_mul(2)), step)?;
        let padded_height =
            round_up_multiple(height.saturating_add(margin_y.saturating_mul(2)), step)?;
        let offset_x = padded_width
            .saturating_sub(width)
            .checked_div(2)
            .unwrap_or_default();
        let offset_y = padded_height
            .saturating_sub(height)
            .checked_div(2)
            .unwrap_or_default();
        Ok(Self {
            width,
            height,
            padded_width,
            padded_height,
            offset_x,
            offset_y,
            scales,
        })
    }

    /// Return the total number of complex samples in the padded grid.
    fn get_padded_len(self) -> Result<usize> {
        self.padded_width
            .checked_mul(self.padded_height)
            .ok_or_else(|| anyhow!("Padded wavelet grid is too large"))
    }

    /// Return the width of the coarsest low-pass approximation subband.
    const fn get_coarse_width(self) -> usize {
        self.padded_width.wrapping_shr(self.scales)
    }

    /// Return the height of the coarsest low-pass approximation subband.
    const fn get_coarse_height(self) -> usize {
        self.padded_height.wrapping_shr(self.scales)
    }
}

/// Fuse a Z stack with the complex Daubechies 6/6-tap EDF algorithm of Forster et al. (2004).
///
/// Each BGRA slice is converted to grayscale with adaptive intensity weights, decomposed with a
/// 2D separable complex Daubechies 6/6-tap wavelet transform, fused by maximum coefficient
/// modulus (averaging the coarsest approximation subband), inverted by taking the real part, and
/// clipped back to the closest original slice pixel per location.
pub(super) fn fuse(planes: &[Arc<RgbaImage>], first: &RgbaImage) -> Result<RgbaImage> {
    let width = usize::try_from(first.width())?;
    let height = usize::try_from(first.height())?;
    if width <= 1 && height <= 1 {
        return Ok(first.clone());
    }

    let weights = compute_channel_weights(planes);
    let grid = PaddedGrid::build(width, height)?;
    let padded_len = grid.get_padded_len()?;
    let x_map: Vec<usize> = (0..grid.padded_width)
        .map(|px| reflect_index(px, grid.offset_x, grid.width))
        .collect();

    let mut fused = allocate_complex_buffer(padded_len)?;
    let mut candidate = allocate_complex_buffer(padded_len)?;
    let mut scratch = allocate_complex_buffer(padded_len)?;

    fill_padded_plane(first, weights, grid, &x_map, &mut fused);
    analyze_plane(&mut fused, &mut scratch, grid);

    for plane in planes.iter().skip(1) {
        fill_padded_plane(plane, weights, grid, &x_map, &mut candidate);
        analyze_plane(&mut candidate, &mut scratch, grid);
        merge_slice_coefficients(&mut fused, &candidate, grid);
    }
    drop(candidate);

    average_approximation_subband(&mut fused, grid, planes.len());
    synthesize_plane(&mut fused, &mut scratch, grid);
    drop(scratch);

    reconstruct_clipped_image(planes, first.dimensions(), &fused, weights, grid)
}

/// Allocate a zero-initialized complex working buffer without panicking on OOM.
fn allocate_complex_buffer(len: usize) -> Result<Vec<Complex>> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(len)?;
    buffer.resize(len, Complex::default());
    Ok(buffer)
}

/// Choose the number of decomposition scales so the coarsest subband stays at least 4 samples wide.
const fn choose_scale_count(width: usize, height: usize) -> u32 {
    let min_dim = if width < height { width } else { height };
    let mut scales = 1u32;
    while scales < MAX_SCALES {
        let next = scales.saturating_add(1);
        if min_dim.wrapping_shr(next) < MIN_COARSE_EXTENT {
            break;
        }
        scales = next;
    }
    scales
}

/// Round `value` up to the next non-zero multiple of `step`.
fn round_up_multiple(value: usize, step: usize) -> Result<usize> {
    let remainder = value.checked_rem(step).unwrap_or_default();
    if remainder == 0 {
        return Ok(value.max(step));
    }
    value
        .checked_add(step.saturating_sub(remainder))
        .ok_or_else(|| anyhow!("Padded wavelet dimension overflow"))
}

/// Map a padded coordinate into `[0, len)` with half-sample symmetric boundary reflection.
fn reflect_index(coord: usize, offset: usize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let period = len.saturating_mul(2);
    if coord < offset {
        let distance = offset.saturating_sub(coord).saturating_sub(1);
        let rem = distance.checked_rem(period).unwrap_or_default();
        if rem < len {
            rem
        } else {
            period.saturating_sub(1).saturating_sub(rem)
        }
    } else if coord < offset.saturating_add(len) {
        coord.saturating_sub(offset)
    } else {
        let distance = coord.saturating_sub(offset.saturating_add(len));
        let rem = distance.checked_rem(period).unwrap_or_default();
        if rem < len {
            len.saturating_sub(1).saturating_sub(rem)
        } else {
            rem.saturating_sub(len)
        }
    }
}

/// Compute adaptive BGR grayscale weights proportional to each channel's mean stack intensity.
fn compute_channel_weights(planes: &[Arc<RgbaImage>]) -> ChannelWeights {
    let [sum_b, sum_g, sum_r] = planes
        .par_iter()
        .map(|plane| {
            let pixels: &[[u8; 4]] = cast_slice(plane.as_raw());
            pixels
                .iter()
                .fold([0u64; 3], |[b, g, r], &[pb, pg, pr, _]| {
                    [
                        b.saturating_add(u64::from(pb)),
                        g.saturating_add(u64::from(pg)),
                        r.saturating_add(u64::from(pr)),
                    ]
                })
        })
        .reduce(
            || [0u64; 3],
            |a, b| {
                [
                    a[0].saturating_add(b[0]),
                    a[1].saturating_add(b[1]),
                    a[2].saturating_add(b[2]),
                ]
            },
        );
    let total = u128::from(sum_b)
        .saturating_add(u128::from(sum_g))
        .saturating_add(u128::from(sum_r));
    let Some(total_f64) = total.to_f64().filter(|&value| value > 0.0) else {
        return ChannelWeights::UNIFORM;
    };
    let blue = (sum_b.to_f64().unwrap_or_default() / total_f64)
        .to_f32()
        .unwrap_or_default();
    let green = (sum_g.to_f64().unwrap_or_default() / total_f64)
        .to_f32()
        .unwrap_or_default();
    let red = (sum_r.to_f64().unwrap_or_default() / total_f64)
        .to_f32()
        .unwrap_or_default();
    ChannelWeights { blue, green, red }
}

/// Convert one BGRA slice to adaptive grayscale and mirror-pad it into `buffer`.
fn fill_padded_plane(
    plane: &RgbaImage,
    weights: ChannelWeights,
    grid: PaddedGrid,
    x_map: &[usize],
    buffer: &mut [Complex],
) {
    let pixels: &[[u8; 4]] = cast_slice(plane.as_raw());
    buffer
        .par_chunks_exact_mut(grid.padded_width)
        .enumerate()
        .for_each(|(py, dst_row)| {
            let sy = reflect_index(py, grid.offset_y, grid.height);
            let row_start = sy.saturating_mul(grid.width);
            let Some(src_row) = pixels.get(row_start..row_start.saturating_add(grid.width)) else {
                return;
            };
            for (dst, &sx) in dst_row.iter_mut().zip(x_map) {
                if let Some(&pixel) = src_row.get(sx) {
                    *dst = Complex::from_real(weights.convert_pixel(pixel));
                }
            }
        });
}

/// Apply the multi-scale 2D separable forward complex Daubechies 6/6-tap transform in place.
fn analyze_plane(buffer: &mut [Complex], scratch: &mut [Complex], grid: PaddedGrid) {
    let mut cw = grid.padded_width;
    let mut ch = grid.padded_height;
    for _ in 0..grid.scales {
        transform_rows(buffer, grid.padded_width, cw, ch, analyze_line);
        transform_columns(buffer, scratch, grid.padded_width, cw, ch, analyze_line);
        cw = cw.checked_div(2).unwrap_or_default();
        ch = ch.checked_div(2).unwrap_or_default();
    }
}

/// Apply the multi-scale 2D separable inverse complex Daubechies 6/6-tap transform in place.
fn synthesize_plane(buffer: &mut [Complex], scratch: &mut [Complex], grid: PaddedGrid) {
    for scale in (0..grid.scales).rev() {
        let cw = grid.padded_width.wrapping_shr(scale);
        let ch = grid.padded_height.wrapping_shr(scale);
        transform_columns(buffer, scratch, grid.padded_width, cw, ch, synthesize_line);
        transform_rows(buffer, grid.padded_width, cw, ch, synthesize_line);
    }
}

/// Transform the active prefix of each row in parallel using a thread-local line buffer.
fn transform_rows(
    buffer: &mut [Complex],
    stride: usize,
    active_width: usize,
    active_height: usize,
    transform: fn(&[Complex], &mut [Complex]),
) {
    buffer
        .par_chunks_exact_mut(stride)
        .take(active_height)
        .for_each_init(
            || vec![Complex::default(); active_width],
            |line_out, row| {
                if let Some(active) = row.get_mut(..active_width) {
                    transform(active, line_out);
                    active.copy_from_slice(line_out);
                }
            },
        );
}

/// Transform the active prefix of each column in parallel via a contiguous transposed scratch slab.
fn transform_columns(
    buffer: &mut [Complex],
    scratch: &mut [Complex],
    stride: usize,
    active_width: usize,
    active_height: usize,
    transform: fn(&[Complex], &mut [Complex]),
) {
    let Some(transposed) = scratch.get_mut(..active_width.saturating_mul(active_height)) else {
        return;
    };
    transposed
        .par_chunks_exact_mut(active_height)
        .enumerate()
        .for_each_init(
            || vec![Complex::default(); active_height],
            |col_in, (x, col_out)| {
                for (y, sample) in col_in.iter_mut().enumerate() {
                    let index = y.saturating_mul(stride).saturating_add(x);
                    *sample = buffer.get(index).copied().unwrap_or_default();
                }
                transform(col_in, col_out);
            },
        );

    buffer
        .par_chunks_exact_mut(stride)
        .take(active_height)
        .enumerate()
        .for_each(|(y, row)| {
            let Some(active) = row.get_mut(..active_width) else {
                return;
            };
            for (x, dst) in active.iter_mut().enumerate() {
                let index = x.saturating_mul(active_height).saturating_add(y);
                if let Some(&value) = transposed.get(index) {
                    *dst = value;
                }
            }
        });
}

/// Run one 1D periodic forward complex Daubechies 6/6-tap analysis step.
fn analyze_line(input: &[Complex], output: &mut [Complex]) {
    let half = input.len().checked_div(2).unwrap_or_default();
    if half == 0 {
        return;
    }
    let last = half.saturating_sub(1);
    let pairs = input.as_chunks::<2>().0;
    let Some((approx, detail)) = output.split_at_mut_checked(half) else {
        return;
    };

    for (i, (low_out, high_out)) in approx.iter_mut().zip(detail.iter_mut()).enumerate() {
        let prev = i.checked_sub(1).unwrap_or(last);
        let next = if i < last { i.saturating_add(1) } else { 0 };
        let [x0, x1] = pairs.get(prev).copied().unwrap_or_default();
        let [x2, x3] = pairs.get(i).copied().unwrap_or_default();
        let [x4, x5] = pairs.get(next).copied().unwrap_or_default();

        *low_out = x0
            .add(x5)
            .mul(H0_CONJ)
            .add(x1.add(x4).mul(H1_CONJ))
            .add(x2.add(x3).mul(H2_CONJ));
        *high_out = x0
            .sub(x5)
            .mul(H0)
            .add(x4.sub(x1).mul(H1))
            .add(x2.sub(x3).mul(H2));
    }
}

/// Run one 1D periodic inverse complex Daubechies 6/6-tap synthesis step (exact adjoint).
fn synthesize_line(input: &[Complex], output: &mut [Complex]) {
    let half = input.len().checked_div(2).unwrap_or_default();
    if half == 0 {
        return;
    }
    let last = half.saturating_sub(1);
    let Some((approx, detail)) = input.split_at_checked(half) else {
        return;
    };
    let out_pairs = output.as_chunks_mut::<2>().0;

    for (i, out_pair) in out_pairs.iter_mut().enumerate() {
        let prev = i.checked_sub(1).unwrap_or(last);
        let next = if i < last { i.saturating_add(1) } else { 0 };
        let ap = approx.get(prev).copied().unwrap_or_default();
        let ac = approx.get(i).copied().unwrap_or_default();
        let an = approx.get(next).copied().unwrap_or_default();
        let dp = detail.get(prev).copied().unwrap_or_default();
        let dc = detail.get(i).copied().unwrap_or_default();
        let dn = detail.get(next).copied().unwrap_or_default();

        let even = an
            .mul(H0)
            .add(dn.mul(H0_CONJ))
            .add(ac.mul(H2))
            .add(dc.mul(H2_CONJ))
            .add(ap.mul(H1))
            .add(dp.mul(H1_CONJ));
        let odd = an
            .mul(H1)
            .sub(dn.mul(H1_CONJ))
            .add(ac.mul(H2))
            .sub(dc.mul(H2_CONJ))
            .add(ap.mul(H0))
            .sub(dp.mul(H0_CONJ));
        *out_pair = [even, odd];
    }
}

/// Fuse one transformed slice into `fused`: max modulus on detail bands, sum on coarsest LL.
fn merge_slice_coefficients(fused: &mut [Complex], candidate: &[Complex], grid: PaddedGrid) {
    let coarse_width = grid.get_coarse_width();
    let coarse_height = grid.get_coarse_height();
    fused
        .par_chunks_exact_mut(grid.padded_width)
        .zip(candidate.par_chunks_exact(grid.padded_width))
        .enumerate()
        .for_each(|(y, (best_row, cand_row))| {
            let detail_start = if y < coarse_height { coarse_width } else { 0 };
            if detail_start > 0
                && let (Some(best_ll), Some(cand_ll)) = (
                    best_row.get_mut(..detail_start),
                    cand_row.get(..detail_start),
                )
            {
                for (best, &cand) in best_ll.iter_mut().zip(cand_ll) {
                    *best = best.add(cand);
                }
            }
            if let (Some(best_detail), Some(cand_detail)) = (
                best_row.get_mut(detail_start..),
                cand_row.get(detail_start..),
            ) {
                for (best, &cand) in best_detail.iter_mut().zip(cand_detail) {
                    if cand.get_modulus_squared() > best.get_modulus_squared() {
                        *best = cand;
                    }
                }
            }
        });
}

/// Divide the accumulated coarsest low-pass subband by the number of slices.
fn average_approximation_subband(fused: &mut [Complex], grid: PaddedGrid, slice_count: usize) {
    let inv_count = slice_count
        .to_f32()
        .filter(|&n| n > 0.0)
        .map_or(1.0, |n| 1.0 / n);
    let coarse_width = grid.get_coarse_width();
    let coarse_height = grid.get_coarse_height();
    fused
        .par_chunks_exact_mut(grid.padded_width)
        .take(coarse_height)
        .for_each(|row| {
            if let Some(ll_row) = row.get_mut(..coarse_width) {
                for coeff in ll_row {
                    *coeff = coeff.scale(inv_count);
                }
            }
        });
}

/// Crop the real part of the inverse transform and restore each pixel via multi-channel clipping.
fn reconstruct_clipped_image(
    planes: &[Arc<RgbaImage>],
    dimensions: (u32, u32),
    reconstructed: &[Complex],
    weights: ChannelWeights,
    grid: PaddedGrid,
) -> Result<RgbaImage> {
    let slice_pixels: Vec<&[[u8; 4]]> = planes
        .iter()
        .map(|plane| cast_slice(plane.as_raw()))
        .collect();
    let row_bytes = grid
        .width
        .checked_mul(4)
        .ok_or_else(|| anyhow!("Output image row size overflow"))?;
    let total_bytes = row_bytes
        .checked_mul(grid.height)
        .ok_or_else(|| anyhow!("Output image size overflow"))?;
    let mut data = Vec::new();
    data.try_reserve_exact(total_bytes)?;
    data.resize(total_bytes, 0);
    data.par_chunks_exact_mut(row_bytes)
        .enumerate()
        .for_each(|(y, out_row)| {
            let padded_row_start = y
                .saturating_add(grid.offset_y)
                .saturating_mul(grid.padded_width)
                .saturating_add(grid.offset_x);
            let Some(target_row) =
                reconstructed.get(padded_row_start..padded_row_start.saturating_add(grid.width))
            else {
                return;
            };
            let src_row_start = y.saturating_mul(grid.width);
            for (x, (dst_pixel, &target)) in out_row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(target_row)
                .enumerate()
            {
                let pixel_index = src_row_start.saturating_add(x);
                let mut best_pixel = slice_pixels
                    .first()
                    .and_then(|slice| slice.get(pixel_index))
                    .copied()
                    .unwrap_or_default();
                let mut best_diff = (target.re - weights.convert_pixel(best_pixel)).abs();
                for slice in slice_pixels.iter().skip(1) {
                    let Some(&candidate) = slice.get(pixel_index) else {
                        continue;
                    };
                    let diff = (target.re - weights.convert_pixel(candidate)).abs();
                    if diff < best_diff {
                        best_diff = diff;
                        best_pixel = candidate;
                    }
                }
                *dst_pixel = best_pixel;
            }
        });
    RgbaImage::from_raw(dimensions.0, dimensions.1, data)
        .ok_or_else(|| anyhow!("Failed to create wavelet projection image"))
}
