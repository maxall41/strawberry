use std::{
    borrow::{Borrow, Cow},
    sync::Arc,
};

use anyhow::{Result, anyhow};
use image::RgbaImage;

use super::{
    EncodedImage, GpuImageProcessor, ImageOperation, TrackedEncoder, buffer_size, pixel_count,
};

/// At or below this sigma the kernel is effectively a single tap, so the image is returned unchanged.
const MIN_SIGMA: f32 = 0.001;

/// The horizontal pass stores one `vec4<f32>` per pixel, the largest buffer in the blur.
const INTERMEDIATE_BYTES_PER_PIXEL: u64 = 16;

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct GaussianBlurUniforms {
    width: u32,
    height: u32,
    radius: u32,
    _padding: u32,
}

/// Normalised one-dimensional Gaussian weights for offsets `0..=radius` of a symmetric kernel
/// that extends three standard deviations to each side.
pub struct GaussianKernel {
    pub(crate) radius: u32,
    pub(crate) weights: Vec<f32>,
}

impl GaussianKernel {
    /// Sample the kernel for `sigma` in f64 and normalise it so that the full kernel sums to one.
    ///
    /// # Errors
    /// Returns an error if the kernel radius does not fit in a `u32` or a weight in an `f32`.
    pub(crate) fn new(sigma: f32) -> Result<Self> {
        let radius: u32 = num_traits::cast((sigma * 3.0).ceil())
            .ok_or_else(|| anyhow!("Gaussian sigma {sigma} is too large"))?;
        let two_sigma_squared = 2.0 * f64::from(sigma).powi(2);
        let unnormalised: Vec<f64> = (0..=radius)
            .map(|offset| (-f64::from(offset).powi(2) / two_sigma_squared).exp())
            .collect();
        // The centre weight is exp(0) = 1 and every other offset is applied on both sides.
        let total = 2.0f64.mul_add(unnormalised.iter().sum(), -1.0);
        let weights = unnormalised
            .iter()
            .map(|weight| num_traits::cast::<f64, f32>(weight / total))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| anyhow!("Gaussian weights are not representable as f32"))?;
        Ok(Self { radius, weights })
    }
}

pub struct GpuGaussianBlur {
    horizontal_pipeline: wgpu::ComputePipeline,
    vertical_pipeline: wgpu::ComputePipeline,
    gpu: Arc<GpuImageProcessor>,
}

impl GpuGaussianBlur {
    /// Compile the horizontal and vertical blur pipelines.
    ///
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Gaussian Blur Shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "shaders/gaussian_blur.wgsl"
                ))),
            })
            .await?;

        Ok(Self {
            horizontal_pipeline: gpu
                .create_entry_point_pipeline(
                    &shader,
                    None,
                    "blur_horizontal",
                    "Gaussian Blur Horizontal Pipeline",
                )
                .await?,
            vertical_pipeline: gpu
                .create_entry_point_pipeline(
                    &shader,
                    None,
                    "blur_vertical",
                    "Gaussian Blur Vertical Pipeline",
                )
                .await?,
            gpu,
        })
    }

    /// Blur the colour channels with a Gaussian of standard deviation `sigma`, keeping alpha.
    ///
    /// # Errors
    /// Returns an error if sigma is too large, image sizes overflow, tile data is invalid, or GPU
    /// readback fails.
    pub async fn apply_blur(&self, image: &RgbaImage, sigma: f32) -> Result<RgbaImage> {
        match create_blur_kernel(sigma)? {
            Some(kernel) => self.process_image(&kernel, image).await,
            None => Ok(image.clone()),
        }
    }

    /// Blur every plane with a Gaussian of standard deviation `sigma`, passing each result to
    /// `deliver` in order.
    ///
    /// # Errors
    /// Returns an error if sigma is too large, image sizes overflow, tile data is invalid, or GPU
    /// readback fails.
    pub async fn apply_blur_to_planes<P: Borrow<RgbaImage> + Sync>(
        &self,
        planes: &[P],
        sigma: f32,
        mut deliver: impl FnMut(RgbaImage) + Send,
    ) -> Result<()> {
        let Some(kernel) = create_blur_kernel(sigma)? else {
            for plane in planes {
                deliver(plane.borrow().clone());
            }
            return Ok(());
        };
        self.process_images(&kernel, planes, deliver).await
    }
}

/// Build the blur kernel for `sigma`, or return `None` when the blur would leave images unchanged.
fn create_blur_kernel(sigma: f32) -> Result<Option<GaussianKernel>> {
    if sigma.is_nan() || sigma <= MIN_SIGMA {
        return Ok(None);
    }
    GaussianKernel::new(sigma).map(Some)
}

impl ImageOperation for GpuGaussianBlur {
    type Params = GaussianKernel;
    const BYTES_PER_PIXEL: u64 = INTERMEDIATE_BYTES_PER_PIXEL;

    /// Return the processor that compiled the blur pipelines.
    fn get_gpu(&self) -> &GpuImageProcessor {
        &self.gpu
    }

    /// Return the kernel radius, the farthest a blurred pixel samples.
    fn get_reach(&self, kernel: &GaussianKernel) -> Result<usize> {
        Ok(usize::try_from(kernel.radius)?)
    }

    /// Record the horizontal then vertical blur passes for one image.
    async fn encode_image<'a>(
        &'a self,
        kernel: &GaussianKernel,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> Result<EncodedImage<'a>> {
        let (width, height) = image.dimensions();
        let pixel_count = pixel_count(width, height)?;

        let input_buffer = self.gpu.create_input_buffer(image).await?;
        let output_buffer = self.gpu.create_output_buffer(pixel_count).await?;
        let horizontal_buffer = self
            .gpu
            .create_scratch_buffer(
                "Gaussian Blur Horizontal Buffer",
                buffer_size(pixel_count, INTERMEDIATE_BYTES_PER_PIXEL)?,
            )
            .await?;
        let weights_buffer = self
            .gpu
            .create_pooled_buffer_init(
                "Gaussian Blur Weights Buffer",
                bytemuck::cast_slice(&kernel.weights),
                wgpu::BufferUsages::STORAGE,
            )
            .await?;
        let uniform_buffer = self
            .gpu
            .create_uniform_buffer(&GaussianBlurUniforms {
                width,
                height,
                radius: kernel.radius,
                _padding: 0,
            })
            .await?;

        let horizontal_bind_group = self
            .gpu
            .create_buffer_bind_group(
                &self.horizontal_pipeline,
                &[
                    &uniform_buffer,
                    &weights_buffer,
                    &input_buffer,
                    &horizontal_buffer,
                ],
                "Gaussian Blur Horizontal Bind Group",
            )
            .await?;
        let vertical_bind_group = self
            .gpu
            .create_buffer_bind_group(
                &self.vertical_pipeline,
                &[
                    &uniform_buffer,
                    &weights_buffer,
                    &input_buffer,
                    &horizontal_buffer,
                    &output_buffer,
                ],
                "Gaussian Blur Vertical Bind Group",
            )
            .await?;

        self.gpu
            .dispatch_compute_with_encoder(
                encoder,
                &self.horizontal_pipeline,
                &horizontal_bind_group,
                width,
                height,
                "Gaussian Blur Horizontal Pass",
            )
            .await?;
        self.gpu
            .dispatch_compute_with_encoder(
                encoder,
                &self.vertical_pipeline,
                &vertical_bind_group,
                width,
                height,
                "Gaussian Blur Vertical Pass",
            )
            .await?;
        Ok(EncodedImage::new(
            output_buffer,
            width,
            height,
            vec![
                input_buffer,
                horizontal_buffer,
                weights_buffer,
                uniform_buffer,
            ],
        ))
    }
}
