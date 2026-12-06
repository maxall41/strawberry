use std::{borrow::Cow, sync::Arc};

use anyhow::{Result, anyhow};
use image::RgbaImage;

use super::{
    EncodedImage, GpuImageProcessor, ImageOperation, PooledBuffer, TrackedEncoder, buffer_size,
    pixel_count,
};

pub struct GpuRollingBall {
    ball_heights_pipeline: wgpu::ComputePipeline,
    erosion_pipeline: wgpu::ComputePipeline,
    reconstruction_pipeline: wgpu::ComputePipeline,
    gpu: Arc<GpuImageProcessor>,
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct RollingBallUniforms {
    width: u32,
    height: u32,
    ball_radius: u32,
    _padding: u32,
}

/// Per-radius lookup tables that let the shader skip offsets outside the ball.
struct BallBuffers<'a> {
    /// Ball heights for offsets `(dx, dy)` in `0..side`, filled on the GPU.
    heights: PooledBuffer<'a>,
    /// For each vertical offset, the widest horizontal offset inside the ball.
    row_half_widths: PooledBuffer<'a>,
    /// `ball_radius + 1`, the side length of the height table.
    side: u32,
}

/// List, for each vertical offset `dy` in `0..=ball_radius`, the largest `dx` with
/// `dx² + dy² ≤ ball_radius²`.
fn compute_row_half_widths(ball_radius: u32) -> Result<Vec<i32>> {
    let square = |value: u32| u64::from(value).pow(2);
    (0..=ball_radius)
        .map(|dy| {
            Ok(i32::try_from(
                square(ball_radius).saturating_sub(square(dy)).isqrt(),
            )?)
        })
        .collect()
}

impl GpuRollingBall {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Rolling Ball Shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "shaders/rolling_ball.wgsl"
                ))),
            })
            .await?;

        Ok(Self {
            ball_heights_pipeline: gpu
                .create_entry_point_pipeline(
                    &shader,
                    None,
                    "ball_heights_pass",
                    "Rolling Ball Heights Pipeline",
                )
                .await?,
            erosion_pipeline: gpu
                .create_entry_point_pipeline(
                    &shader,
                    None,
                    "erosion_pass",
                    "Rolling Ball Erosion Pipeline",
                )
                .await?,
            reconstruction_pipeline: gpu
                .create_entry_point_pipeline(
                    &shader,
                    None,
                    "main",
                    "Rolling Ball Reconstruction Pipeline",
                )
                .await?,
            gpu,
        })
    }

    /// Apply rolling ball background subtraction to an image.
    ///
    /// # Arguments
    ///
    /// * `image` - The input RGBA image to process
    /// * `ball_radius` - The radius of the rolling ball in pixels. Larger values
    ///   remove more of the background but may also remove features of interest.
    ///   Typical values range from 10-100 pixels depending on image size and
    ///   background characteristics.
    ///
    /// # Returns
    ///
    /// A new RGBA image with background subtracted. The output preserves the
    /// alpha channel from the input image.
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_rolling_ball(
        &self,
        image: &RgbaImage,
        ball_radius: u32,
    ) -> Result<RgbaImage> {
        self.process_image(&ball_radius, image).await
    }

    /// Allocate the ball-height table and upload the per-row half widths of a ball.
    async fn create_ball_buffers(&self, ball_radius: u32) -> Result<BallBuffers<'_>> {
        let side = ball_radius
            .checked_add(1)
            .ok_or_else(|| anyhow!("Ball radius overflow"))?;
        let heights = self
            .gpu
            .create_scratch_buffer(
                "Rolling Ball Heights Buffer",
                buffer_size(pixel_count(side, side)?, 4)?,
            )
            .await?;
        let row_half_widths = self
            .gpu
            .create_pooled_buffer_init(
                "Rolling Ball Row Half Widths Buffer",
                bytemuck::cast_slice(&compute_row_half_widths(ball_radius)?),
                wgpu::BufferUsages::STORAGE,
            )
            .await?;
        Ok(BallBuffers {
            heights,
            row_half_widths,
            side,
        })
    }
}

/// Subtract the background left under a ball of radius `Params` rolled beneath the luminance.
impl ImageOperation for GpuRollingBall {
    type Params = u32;
    const BYTES_PER_PIXEL: u64 = 4;

    /// Return the processor that compiled the rolling-ball pipelines.
    fn get_gpu(&self) -> &GpuImageProcessor {
        &self.gpu
    }

    /// Return twice the ball radius: reconstruction samples eroded pixels one radius away, and
    /// each of those depends on another radius of the image.
    fn get_reach(&self, &ball_radius: &u32) -> Result<usize> {
        usize::try_from(ball_radius)?
            .checked_mul(2)
            .ok_or_else(|| anyhow!("Rolling ball reach overflow"))
    }

    /// Record the ball-height, erosion, and reconstruction passes for one image.
    async fn encode_image<'a>(
        &'a self,
        &ball_radius: &u32,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> Result<EncodedImage<'a>> {
        let gpu = &self.gpu;
        let (width, height) = image.dimensions();
        let pixel_count = pixel_count(width, height)?;

        let input_buffer = gpu.create_input_buffer(image).await?;
        let output_buffer = gpu.create_output_buffer(pixel_count).await?;
        let eroded_buffer = gpu
            .create_scratch_buffer(
                "Rolling Ball Eroded Luminance Buffer",
                buffer_size(pixel_count, 4)?,
            )
            .await?;
        let ball = self.create_ball_buffers(ball_radius).await?;

        let uniforms = RollingBallUniforms {
            width,
            height,
            ball_radius,
            _padding: 0,
        };
        let uniform_buffer = gpu.create_uniform_buffer(&uniforms).await?;

        let ball_heights_bind_group = gpu
            .create_indexed_buffer_bind_group(
                &self.ball_heights_pipeline,
                &[(0, &uniform_buffer), (4, &ball.heights)],
                "Rolling Ball Heights Bind Group",
            )
            .await?;
        let erosion_bind_group = gpu
            .create_indexed_buffer_bind_group(
                &self.erosion_pipeline,
                &[
                    (0, &uniform_buffer),
                    (2, &input_buffer),
                    (3, &eroded_buffer),
                    (4, &ball.heights),
                    (5, &ball.row_half_widths),
                ],
                "Rolling Ball Erosion Bind Group",
            )
            .await?;
        let reconstruction_bind_group = gpu
            .create_indexed_buffer_bind_group(
                &self.reconstruction_pipeline,
                &[
                    (0, &uniform_buffer),
                    (1, &output_buffer),
                    (2, &input_buffer),
                    (3, &eroded_buffer),
                    (4, &ball.heights),
                    (5, &ball.row_half_widths),
                ],
                "Rolling Ball Reconstruction Bind Group",
            )
            .await?;

        gpu.dispatch_compute_with_encoder(
            encoder,
            &self.ball_heights_pipeline,
            &ball_heights_bind_group,
            ball.side,
            ball.side,
            "Rolling Ball Heights Pass",
        )
        .await?;
        gpu.dispatch_compute_with_encoder(
            encoder,
            &self.erosion_pipeline,
            &erosion_bind_group,
            width,
            height,
            "Rolling Ball Erosion Pass",
        )
        .await?;
        gpu.dispatch_compute_with_encoder(
            encoder,
            &self.reconstruction_pipeline,
            &reconstruction_bind_group,
            width,
            height,
            "Rolling Ball Reconstruction Pass",
        )
        .await?;

        let BallBuffers {
            heights,
            row_half_widths,
            ..
        } = ball;
        Ok(EncodedImage::new(
            output_buffer,
            width,
            height,
            vec![
                input_buffer,
                eroded_buffer,
                heights,
                row_half_widths,
                uniform_buffer,
            ],
        ))
    }
}
