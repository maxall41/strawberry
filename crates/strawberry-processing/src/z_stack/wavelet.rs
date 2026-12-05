use std::sync::Arc;

use anyhow::Result;
use image::RgbaImage;
use num_traits::ToPrimitive;
use rayon::prelude::*;

use super::pixel_count;

const SCALES: [usize; 4] = [1, 2, 4, 8];
type Coefficient = [f32; 4];

/// Fuse Haar coefficients by maximum luminance magnitude, as in real-wavelet EDF.
/// All four BGRA components of a coefficient come from the same slice.
pub(super) fn fuse(planes: &[Arc<RgbaImage>], first: &RgbaImage) -> Result<RgbaImage> {
    let width = usize::try_from(first.width())?;
    let count = pixel_count(first.width(), first.height())?;
    let mut fused = Vec::new();
    fused.try_reserve_exact(count)?;
    fused.resize(count, [0.0; 4]);
    analyze_plane(first, &mut fused, width);

    let mut candidate = Vec::new();
    candidate.try_reserve_exact(count)?;
    candidate.resize(count, [0.0; 4]);
    for plane in planes.iter().skip(1) {
        analyze_plane(plane, &mut candidate, width);
        fused
            .par_iter_mut()
            .zip(&candidate)
            .for_each(|(best, candidate)| {
                if measure_luminance(candidate) > measure_luminance(best) {
                    *best = *candidate;
                }
            });
    }
    drop(candidate);

    for stride in SCALES.into_iter().rev() {
        transform_columns(&mut fused, width, stride, merge_pair);
        transform_rows(&mut fused, width, stride, merge_pair);
    }
    let mut result = first.clone();
    result
        .as_mut()
        .par_chunks_exact_mut(4)
        .zip(fused)
        .for_each(|(pixel, samples)| {
            for (component, sample) in pixel.iter_mut().zip(samples) {
                *component = sample.round().clamp(0.0, 255.0).to_u8().unwrap_or_default();
            }
        });
    Ok(result)
}

/// Convert a plane to coefficients with successive separable Haar transforms.
fn analyze_plane(plane: &RgbaImage, coefficients: &mut [Coefficient], width: usize) {
    let pixels: &[[u8; 4]] = bytemuck::cast_slice(plane.as_raw());
    coefficients
        .par_iter_mut()
        .zip(pixels)
        .for_each(|(coefficient, pixel)| {
            *coefficient = pixel.map(f32::from);
        });
    for stride in SCALES {
        transform_rows(coefficients, width, stride, split_pair);
        transform_columns(coefficients, width, stride, split_pair);
    }
}

/// Score a coefficient in BGRA order using the magnitude of its luminance.
fn measure_luminance(&[b, g, r, _]: &Coefficient) -> f32 {
    299.0f32.mul_add(r, 587.0f32.mul_add(g, 114.0 * b)).abs()
}

/// Transform horizontal pairs on the rows active at this scale.
fn transform_rows(
    coefficients: &mut [Coefficient],
    width: usize,
    stride: usize,
    transform: impl Fn(&mut Coefficient, &mut Coefficient) + Sync,
) {
    coefficients
        .par_chunks_mut(width.saturating_mul(stride))
        .for_each(|rows| {
            let Some(row) = rows.get_mut(..width) else {
                return;
            };
            for pair in row.chunks_mut(stride.saturating_mul(2)) {
                if let Some((left, right)) = pair.split_at_mut_checked(stride)
                    && let (Some(left), Some(right)) = (left.first_mut(), right.first_mut())
                {
                    transform(left, right);
                }
            }
        });
}

/// Transform vertical pairs, carrying any unpaired edge row into the next scale.
fn transform_columns(
    coefficients: &mut [Coefficient],
    width: usize,
    stride: usize,
    transform: impl Fn(&mut Coefficient, &mut Coefficient) + Sync,
) {
    let offset = width.saturating_mul(stride);
    coefficients
        .par_chunks_mut(offset.saturating_mul(2))
        .for_each(|rows| {
            if let Some((top, bottom)) = rows.split_at_mut_checked(offset) {
                let top = top.iter_mut().take(width).step_by(stride);
                let bottom = bottom.iter_mut().take(width).step_by(stride);
                for (top, bottom) in top.zip(bottom) {
                    transform(top, bottom);
                }
            }
        });
}

/// Move the average and signed detail of each pair into its even and odd samples.
fn split_pair(even: &mut Coefficient, odd: &mut Coefficient) {
    for (even, odd) in even.iter_mut().zip(odd) {
        let detail = (*even - *odd) * 0.5;
        *even = f32::midpoint(*even, *odd);
        *odd = detail;
    }
}

/// Invert one pair of Haar coefficients to recover its samples.
fn merge_pair(even: &mut Coefficient, odd: &mut Coefficient) {
    for (even, odd) in even.iter_mut().zip(odd) {
        let second = *even - *odd;
        *even += *odd;
        *odd = second;
    }
}
