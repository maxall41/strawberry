use std::{borrow::Cow, sync::Arc};

use anyhow::Result;
use image::RgbaImage;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use super::{
    EncodedImage, GpuImageProcessor, ImageOperation, TrackedEncoder, buffer_size, pixel_count,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ThresholdType {
    Absolute(f32),
    Relative(f32),
    None,
}

impl ThresholdType {
    /// Return the luminance a pixel must reach in `image` to be marked as a peak.
    fn get_luminance_threshold(&self, image: &RgbaImage) -> f32 {
        match *self {
            // A NaN threshold falls back to zero instead of disqualifying every pixel.
            Self::Absolute(value) => value.max(0.0),
            Self::Relative(value) => get_max_luminance(image) * value,
            Self::None => 0.0,
        }
    }
}

/// Return the brightest BT.601 luminance among the image's BGRA pixels.
fn get_max_luminance(image: &RgbaImage) -> f32 {
    // Maximum is order-independent, so the parallel reduction matches a serial scan exactly.
    image
        .as_raw()
        .par_chunks(64 * 1024)
        .map(|chunk| {
            chunk
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[blue, green, red, _alpha]| {
                    let r = f32::from(red) / 255.0;
                    let g = f32::from(green) / 255.0;
                    let b = f32::from(blue) / 255.0;
                    0.114f32.mul_add(b, 0.587f32.mul_add(g, 0.299 * r))
                })
                .fold(0.0f32, f32::max)
        })
        .reduce(|| 0.0, f32::max)
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct LocalMaximaUniforms {
    width: u32,
    height: u32,
    min_distance: u32,
    exclude_border: u32,
    threshold: f32,
    _padding: [f32; 3],
}

pub struct GpuLocalMaxima {
    luminance_pipeline: wgpu::ComputePipeline,
    row_max_pipeline: wgpu::ComputePipeline,
    peak_pipeline: wgpu::ComputePipeline,
    gpu: Arc<GpuImageProcessor>,
}

impl GpuLocalMaxima {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Local Maxima Shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "shaders/local_maxima.wgsl"
                ))),
            })
            .await?;

        // All passes share one layout, so a single bind group serves every pass.
        let writable = wgpu::BufferBindingType::Storage { read_only: false };
        let pipeline_layout = gpu
            .create_buffer_pipeline_layout(
                "Local Maxima Layout",
                &[
                    wgpu::BufferBindingType::Uniform,
                    writable,
                    wgpu::BufferBindingType::Storage { read_only: true },
                    writable,
                    writable,
                ],
            )
            .await?;

        let create_pipeline = async |entry_point: &str, label: &str| {
            gpu.create_entry_point_pipeline(&shader, Some(&pipeline_layout), entry_point, label)
                .await
        };

        Ok(Self {
            luminance_pipeline: create_pipeline(
                "compute_luminance",
                "Local Maxima Luminance Pipeline",
            )
            .await?,
            row_max_pipeline: create_pipeline("compute_row_max", "Local Maxima Row Max Pipeline")
                .await?,
            peak_pipeline: create_pipeline("main", "Local Maxima Pipeline").await?,
            gpu,
        })
    }

    /// Mark the pixels that are the brightest within `min_distance` and reach `threshold`.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_local_maxima(
        &self,
        image: &RgbaImage,
        min_distance: u32,
        threshold: ThresholdType,
        exclude_border: bool,
    ) -> Result<RgbaImage> {
        // Resolved once for the whole image, so every tile applies the same cutoff.
        let search = PeakSearch {
            min_distance,
            luminance_threshold: threshold.get_luminance_threshold(image),
            exclude_border,
        };
        self.process_image(&search, image).await
    }
}

/// The settings of one peak search, with its luminance cutoff resolved for the whole image.
pub struct PeakSearch {
    min_distance: u32,
    luminance_threshold: f32,
    exclude_border: bool,
}

impl ImageOperation for GpuLocalMaxima {
    type Params = PeakSearch;
    const BYTES_PER_PIXEL: u64 = 4;

    /// Return the processor that compiled the peak-search pipelines.
    fn get_gpu(&self) -> &GpuImageProcessor {
        &self.gpu
    }

    /// Return how far the peak test reads: `min_distance`, or twice that with border exclusion.
    fn get_reach(&self, search: &PeakSearch) -> Result<usize> {
        let min_distance = usize::try_from(search.min_distance)?;
        // A tied neighbour within `min_distance` counts only outside the excluded border, which a
        // tile measures from its own edges, so a tile edge then affects pixels twice as far away.
        let reach = if search.exclude_border {
            min_distance.saturating_mul(2)
        } else {
            min_distance
        };
        Ok(reach)
    }

    /// Record the luminance, row-maximum, and peak passes for one image.
    async fn encode_image<'a>(
        &'a self,
        search: &PeakSearch,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> Result<EncodedImage<'a>> {
        let (width, height) = image.dimensions();
        let pixel_count = pixel_count(width, height)?;

        let input_buffer = self.gpu.create_input_buffer(image).await?;
        let output_buffer = self.gpu.create_output_buffer(pixel_count).await?;
        let plane_size = buffer_size(pixel_count, 4)?;
        let luminance_buffer = self
            .gpu
            .create_scratch_buffer("Local Maxima Luminance Buffer", plane_size)
            .await?;
        let row_max_buffer = self
            .gpu
            .create_scratch_buffer("Local Maxima Row Max Buffer", plane_size)
            .await?;

        let uniforms = LocalMaximaUniforms {
            width,
            height,
            min_distance: search.min_distance,
            exclude_border: u32::from(search.exclude_border),
            threshold: search.luminance_threshold,
            _padding: [0.0; 3],
        };
        let uniform_buffer = self.gpu.create_uniform_buffer(&uniforms).await?;

        let bind_group = self
            .gpu
            .create_buffer_bind_group(
                &self.peak_pipeline,
                &[
                    &uniform_buffer,
                    &output_buffer,
                    &input_buffer,
                    &luminance_buffer,
                    &row_max_buffer,
                ],
                "Local Maxima Bind Group",
            )
            .await?;
        for (pipeline, pass_label) in [
            (&self.luminance_pipeline, "Local Maxima Luminance Pass"),
            (&self.row_max_pipeline, "Local Maxima Row Max Pass"),
            (&self.peak_pipeline, "Local Maxima Pass"),
        ] {
            self.gpu
                .dispatch_compute_with_encoder(
                    encoder,
                    pipeline,
                    &bind_group,
                    width,
                    height,
                    pass_label,
                )
                .await?;
        }
        Ok(EncodedImage::new(
            output_buffer,
            width,
            height,
            vec![
                input_buffer,
                luminance_buffer,
                row_max_buffer,
                uniform_buffer,
            ],
        ))
    }
}
