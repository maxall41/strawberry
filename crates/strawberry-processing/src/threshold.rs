use std::{borrow::Borrow, sync::Arc};

use anyhow::Result;
use image::RgbaImage;

mod auto;
pub use auto::AutoThresholdMethod;
use auto::luminance_histogram;

use super::{
    GpuImageProcessor, ImageOperation,
    pixel_pass::{PassUniforms, PixelPass},
};

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct ThresholdUniforms {
    width: u32,
    height: u32,
    // Histogram bin (0–255), widened only for the WGSL uniform layout.
    threshold: u32,
    _padding: u32,
}

impl PassUniforms for ThresholdUniforms {
    type Params = u8;

    /// Widen the histogram-bin cutoff for the shader.
    fn new(width: u32, height: u32, threshold: &u8) -> Self {
        Self {
            width,
            height,
            threshold: u32::from(*threshold),
            _padding: 0,
        }
    }
}

pub struct GpuThreshold {
    pass: PixelPass<ThresholdUniforms>,
}

impl GpuThreshold {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            pass: PixelPass::new(gpu, "Threshold", include_str!("shaders/threshold.wgsl"), 0)
                .await?,
        })
    }

    /// Apply a histogram-bin cutoff; foreground pixels have levels strictly above it.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_threshold(&self, image: &RgbaImage, threshold: u8) -> Result<RgbaImage> {
        self.pass.process_image(&threshold, image).await
    }

    /// Apply one histogram-bin cutoff to every plane, passing each result to `deliver` in order.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_threshold_to_planes<P: Borrow<RgbaImage> + Sync>(
        &self,
        planes: &[P],
        threshold: u8,
        deliver: impl FnMut(RgbaImage) + Send,
    ) -> Result<()> {
        self.pass.process_images(&threshold, planes, deliver).await
    }

    /// Select a global threshold from this image's histogram, then apply it on the GPU.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_auto_threshold(
        &self,
        image: &RgbaImage,
        method: AutoThresholdMethod,
    ) -> Result<RgbaImage> {
        let threshold = method.threshold(&luminance_histogram(image));
        self.apply_threshold(image, threshold).await
    }
}
