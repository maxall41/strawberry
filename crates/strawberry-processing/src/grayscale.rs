use std::sync::Arc;

use anyhow::Result;
use image::RgbaImage;

use super::{
    GpuImageProcessor, ImageOperation,
    pixel_pass::{ImageSizeUniforms, PixelPass},
};

pub struct GpuGrayscale {
    pass: PixelPass<ImageSizeUniforms>,
}

impl GpuGrayscale {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            pass: PixelPass::new(gpu, "Grayscale", include_str!("shaders/grayscale.wgsl"), 0)
                .await?,
        })
    }

    /// Replace each pixel's colour with its luminance, keeping alpha.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_grayscale(&self, image: &RgbaImage) -> Result<RgbaImage> {
        self.pass.process_image(&(), image).await
    }
}
