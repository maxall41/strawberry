use std::{borrow::Borrow, sync::Arc};

use anyhow::Result;
use image::RgbaImage;

use super::{
    GpuImageProcessor, ImageOperation,
    pixel_pass::{PassUniforms, PixelPass},
};

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct SobelUniforms {
    width: u32,
    height: u32,
    threshold: f32,
    _padding: f32,
}

impl PassUniforms for SobelUniforms {
    type Params = Option<f32>;

    /// Pass the edge-magnitude threshold, or zero when edges are not binarised.
    fn new(width: u32, height: u32, threshold: &Option<f32>) -> Self {
        Self {
            width,
            height,
            threshold: threshold.unwrap_or(0.0),
            _padding: 0.0,
        }
    }
}

pub struct GpuSobel {
    pass: PixelPass<SobelUniforms>,
}

impl GpuSobel {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let source = concat!(
            include_str!("shaders/sobel_math.wgsl"),
            include_str!("shaders/sobel.wgsl")
        );
        // The 3 × 3 kernel reads each pixel's direct neighbours.
        Ok(Self {
            pass: PixelPass::new(gpu, "Sobel", source, 1).await?,
        })
    }

    /// Compute Sobel edge magnitudes, binarised at `threshold` when one is given.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_sobel(
        &self,
        image: &RgbaImage,
        threshold: Option<f32>,
    ) -> Result<RgbaImage> {
        self.pass.process_image(&threshold, image).await
    }

    /// Compute Sobel edges for every plane, passing each result to `deliver` in order.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_sobel_to_planes<P: Borrow<RgbaImage> + Sync>(
        &self,
        planes: &[P],
        threshold: Option<f32>,
        deliver: impl FnMut(RgbaImage) + Send,
    ) -> Result<()> {
        self.pass.process_images(&threshold, planes, deliver).await
    }
}
