use std::{borrow::Borrow, sync::Arc};

use anyhow::Result;
use image::RgbaImage;

use super::{
    GpuImageProcessor, ImageOperation,
    pixel_pass::{PassUniforms, PixelPass},
};

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct ContrastUniforms {
    width: u32,
    height: u32,
    min_value: f32,
    max_value: f32,
}

/// The input levels that map to black and to white.
struct ContrastRange {
    min_value: f32,
    max_value: f32,
}

impl PassUniforms for ContrastUniforms {
    type Params = ContrastRange;

    /// Pass the levels that map to black and to white.
    fn new(width: u32, height: u32, range: &ContrastRange) -> Self {
        Self {
            width,
            height,
            min_value: range.min_value,
            max_value: range.max_value,
        }
    }
}

pub struct GpuContrast {
    pass: PixelPass<ContrastUniforms>,
}

impl GpuContrast {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            pass: PixelPass::new(gpu, "Contrast", include_str!("shaders/contrast.wgsl"), 0).await?,
        })
    }

    /// Linearly remap levels so that `min_value` becomes black and `max_value` white.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_contrast(
        &self,
        image: &RgbaImage,
        min_value: f32,
        max_value: f32,
    ) -> Result<RgbaImage> {
        let range = ContrastRange {
            min_value,
            max_value,
        };
        self.pass.process_image(&range, image).await
    }

    /// Remap the levels of every plane, passing each result to `deliver` in order.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_contrast_to_planes<P: Borrow<RgbaImage> + Sync>(
        &self,
        planes: &[P],
        min_value: f32,
        max_value: f32,
        deliver: impl FnMut(RgbaImage) + Send,
    ) -> Result<()> {
        let range = ContrastRange {
            min_value,
            max_value,
        };
        self.pass.process_images(&range, planes, deliver).await
    }
}
