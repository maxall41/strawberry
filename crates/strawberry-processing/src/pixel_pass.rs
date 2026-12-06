//! Operations that compute an image with one compute pass over its pixels.
use std::{borrow::Cow, marker::PhantomData, sync::Arc};

use anyhow::Result;
use image::RgbaImage;

use crate::{EncodedImage, GpuImageProcessor, ImageOperation, TrackedEncoder, pixel_count};

/// A pass's uniforms for one image, built from its size and the operation's settings.
pub trait PassUniforms: bytemuck::Pod + Send + Sync {
    /// The settings shared by every image that one call processes.
    type Params: Sync;

    /// Build the uniforms for a `width` × `height` image.
    fn new(width: u32, height: u32, params: &Self::Params) -> Self;
}

/// Uniforms holding only the image size, for passes without settings.
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct ImageSizeUniforms {
    width: u32,
    height: u32,
}

impl PassUniforms for ImageSizeUniforms {
    type Params = ();

    /// Record the image size.
    fn new(width: u32, height: u32, (): &()) -> Self {
        Self { width, height }
    }
}

/// One compute pass over every pixel of packed BGRA images. The shader's `main` entry point
/// binds the uniforms `U`, then the output pixels, then the input pixels.
pub struct PixelPass<U> {
    pipeline: wgpu::ComputePipeline,
    label: &'static str,
    reach: usize,
    gpu: Arc<GpuImageProcessor>,
    uniforms: PhantomData<U>,
}

impl<U: PassUniforms> PixelPass<U> {
    /// Compile `source`, whose output pixels read input pixels at most `reach` pixels away.
    ///
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub(crate) async fn new(
        gpu: Arc<GpuImageProcessor>,
        label: &'static str,
        source: &'static str,
        reach: usize,
    ) -> Result<Self> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(source)),
            })
            .await?;
        Ok(Self {
            pipeline: gpu
                .create_entry_point_pipeline(&shader, None, "main", label)
                .await?,
            label,
            reach,
            gpu,
            uniforms: PhantomData,
        })
    }
}

impl<U: PassUniforms> ImageOperation for PixelPass<U> {
    type Params = U::Params;
    const BYTES_PER_PIXEL: u64 = 4;

    /// Return the processor that compiled the pass.
    fn get_gpu(&self) -> &GpuImageProcessor {
        &self.gpu
    }

    /// Return the reach given when the pass was compiled.
    fn get_reach(&self, _: &U::Params) -> Result<usize> {
        Ok(self.reach)
    }

    /// Record the pass for one image.
    async fn encode_image<'a>(
        &'a self,
        params: &U::Params,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> Result<EncodedImage<'a>> {
        let (width, height) = image.dimensions();
        let input_buffer = self.gpu.create_input_buffer(image).await?;
        let output_buffer = self
            .gpu
            .create_output_buffer(pixel_count(width, height)?)
            .await?;
        let uniform_buffer = self
            .gpu
            .create_uniform_buffer(&U::new(width, height, params))
            .await?;
        let bind_group = self
            .gpu
            .create_buffer_bind_group(
                &self.pipeline,
                &[&uniform_buffer, &output_buffer, &input_buffer],
                self.label,
            )
            .await?;
        self.gpu
            .dispatch_compute_with_encoder(
                encoder,
                &self.pipeline,
                &bind_group,
                width,
                height,
                self.label,
            )
            .await?;
        Ok(EncodedImage::new(
            output_buffer,
            width,
            height,
            vec![input_buffer, uniform_buffer],
        ))
    }
}
