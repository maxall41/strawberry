use std::sync::Arc;

use anyhow::Result;
use image::RgbaImage;

use super::{
    GpuImageProcessor, ImageOperation,
    pixel_pass::{ImageSizeUniforms, PixelPass},
};

pub struct GpuColorspaceConverter {
    pass: PixelPass<ImageSizeUniforms>,
}

impl GpuColorspaceConverter {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            pass: PixelPass::new(
                gpu,
                "Colorspace Conversion",
                include_str!("shaders/colorspace.wgsl"),
                0,
            )
            .await?,
        })
    }

    /// Swap the red and blue channels to turn the pipeline's internal BGRA pixels into RGBA.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn convert_bgra_to_rgba(&self, image: &RgbaImage) -> Result<RgbaImage> {
        self.pass.process_image(&(), image).await
    }
}
