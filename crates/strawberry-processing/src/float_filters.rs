//! Reusable floating-point GPU filters. Values are never clipped to display range.
use crate::{
    GpuImageProcessor, PooledBuffer, ReadbackBuffer, TrackedEncoder, buffer_size,
    gaussian_blur::GaussianKernel, pixel_count,
};
use anyhow::{Context, Result, ensure};
use image::RgbaImage;
use std::{borrow::Cow, sync::Arc};
use wgpu::BufferUsages;

/// Bytes per pixel of one floating-point plane.
pub(crate) const PLANE_BYTES_PER_PIXEL: u64 = 4;
/// Membrane projection writes one plane per projection.
const MEMBRANE_PLANES: u64 = 6;
/// Bytes per pixel of the largest buffer a batch allocates: the membrane projection planes.
pub(crate) const MAX_BATCH_BYTES_PER_PIXEL: u64 = MEMBRANE_PLANES * PLANE_BYTES_PER_PIXEL;

/// Channel to extract from internal BGRA pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterChannel {
    Luminance,
    Red,
    Green,
    Blue,
}

impl FilterChannel {
    /// Return the identifier the channel shader uses for this channel.
    const fn get_shader_code(self) -> u32 {
        match self {
            Self::Luminance => 0,
            Self::Red => 1,
            Self::Green => 2,
            Self::Blue => 3,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    width: u32,
    height: u32,
    radius: u32,
    channel: u32,
}

/// One floating-point plane held in a pooled GPU buffer, which returns to the pool when the
/// last copy is dropped.
#[derive(Clone)]
pub(crate) struct GpuPlane<'a>(ReadbackBuffer<'a>);

/// Consecutive floating-point planes held in one pooled GPU buffer.
pub(crate) struct GpuPlanes<'a>(pub(crate) ReadbackBuffer<'a>);

impl<'a> From<GpuPlane<'a>> for GpuPlanes<'a> {
    /// Treat a single plane as a group of one for readback.
    fn from(plane: GpuPlane<'a>) -> Self {
        Self(plane.0)
    }
}

/// Packed internal BGRA pixels held in a pooled GPU buffer.
pub(crate) struct GpuPixels<'a>(pub(crate) PooledBuffer<'a>);

/// One compute pipeline per filter entry point; the entry points share the shader's helpers.
struct FilterPipelines {
    channel: wgpu::ComputePipeline,
    gaussian_rows: wgpu::ComputePipeline,
    gaussian_columns: wgpu::ComputePipeline,
    sobel: wgpu::ComputePipeline,
    hessian: wgpu::ComputePipeline,
    difference: wgpu::ComputePipeline,
    membrane: wgpu::ComputePipeline,
    pack_gray: wgpu::ComputePipeline,
}

impl FilterPipelines {
    /// Compile the filter shader and create a pipeline for each of its entry points.
    async fn new(gpu: &GpuImageProcessor) -> Result<Self> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Floating point filters"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(concat!(
                    include_str!("shaders/sobel_math.wgsl"),
                    include_str!("shaders/hessian_math.wgsl"),
                    include_str!("shaders/difference_of_gaussians.wgsl"),
                    include_str!("shaders/float_filters.wgsl")
                ))),
            })
            .await?;
        let create_pipeline = async |entry_point| {
            gpu.create_entry_point_pipeline(&shader, None, entry_point, entry_point)
                .await
        };
        Ok(Self {
            channel: create_pipeline("channel").await?,
            gaussian_rows: create_pipeline("gaussian_rows").await?,
            gaussian_columns: create_pipeline("gaussian_columns").await?,
            sobel: create_pipeline("sobel").await?,
            hessian: create_pipeline("hessian").await?,
            difference: create_pipeline("difference").await?,
            membrane: create_pipeline("membrane").await?,
            pack_gray: create_pipeline("pack_gray").await?,
        })
    }
}

pub struct GpuFloatFilters {
    gpu: Arc<GpuImageProcessor>,
    pipelines: FilterPipelines,
    /// Line-kernel offsets, uploaded to a pooled buffer by each membrane projection.
    membrane_kernels: Vec<f32>,
}
impl GpuFloatFilters {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            pipelines: FilterPipelines::new(&gpu).await?,
            gpu,
            membrane_kernels: create_membrane_kernels(),
        })
    }

    /// Return the processor that compiled the filters.
    pub(crate) fn get_gpu(&self) -> &GpuImageProcessor {
        &self.gpu
    }

    /// Start recording filters over `width` × `height` planes into `encoder`.
    ///
    /// # Errors
    /// Returns an error if the planes are empty or exceed GPU buffer limits.
    pub(crate) fn begin_batch<'a, 'e>(
        &'a self,
        encoder: &'e mut TrackedEncoder<'a>,
        width: u32,
        height: u32,
    ) -> Result<FilterBatch<'a, 'e>> {
        let pixels = pixel_count(width, height)?;
        ensure!(pixels > 0, "Invalid filter input");
        let plane_bytes = buffer_size(pixels, PLANE_BYTES_PER_PIXEL)?;
        ensure!(
            plane_bytes <= self.gpu.device.limits().max_storage_buffer_binding_size,
            "Tile exceeds GPU buffer limits"
        );
        Ok(FilterBatch {
            filters: self,
            encoder,
            width,
            height,
            plane_bytes,
        })
    }
}

/// Filters recorded into one command encoder. Intermediate planes stay on the GPU until the
/// encoder's owner submits it and reads the outputs back.
pub(crate) struct FilterBatch<'a, 'e> {
    filters: &'a GpuFloatFilters,
    encoder: &'e mut TrackedEncoder<'a>,
    width: u32,
    height: u32,
    plane_bytes: u64,
}

impl<'a> FilterBatch<'a, '_> {
    /// Uniforms for a pass over the batch's planes with no radius or channel.
    const fn create_params(&self) -> Params {
        Params {
            width: self.width,
            height: self.height,
            radius: 0,
            channel: 0,
        }
    }

    /// Upload internal BGRA pixels with the batch's dimensions.
    pub(crate) async fn upload_pixels(&self, image: &RgbaImage) -> Result<GpuPixels<'a>> {
        ensure!(
            image.dimensions() == (self.width, self.height),
            "Filter image dimensions differ"
        );
        Ok(GpuPixels(
            self.filters.gpu.create_input_buffer(image).await?,
        ))
    }

    /// Encode one entry point over every pixel into a new pooled buffer of `planes` planes.
    /// The shader binds the uniforms, then the output, then `inputs` in order.
    async fn apply_filter(
        &mut self,
        pipeline: &wgpu::ComputePipeline,
        params: Params,
        planes: u64,
        inputs: &[&wgpu::Buffer],
        label: &str,
    ) -> Result<ReadbackBuffer<'a>> {
        let gpu = &self.filters.gpu;
        let size = self
            .plane_bytes
            .checked_mul(planes)
            .context("GPU buffer size overflow")?;
        ensure!(
            size <= gpu.device.limits().max_storage_buffer_binding_size,
            "Tile exceeds GPU buffer limits"
        );
        // Any plane may be read back, as segmentation reads its source and intermediate planes.
        let output = gpu.create_readback_buffer(label, size).await?;
        // The batch's encoder stays open until submission, so the pool will not hand this
        // per-pass uniform buffer out again before the pass has run.
        let uniforms = gpu.create_uniform_buffer(&params).await?;
        let mut bindings: Vec<&wgpu::Buffer> = vec![&uniforms, &output];
        bindings.extend_from_slice(inputs);
        let group = gpu
            .create_buffer_bind_group(pipeline, &bindings, label)
            .await?;
        gpu.dispatch_compute_with_encoder(
            self.encoder,
            pipeline,
            &group,
            self.width,
            self.height,
            label,
        )
        .await?;
        Ok(output)
    }

    /// Extract luminance or a color channel from internal BGRA pixels.
    pub(crate) async fn extract_channel(
        &mut self,
        pixels: &GpuPixels<'_>,
        channel: FilterChannel,
    ) -> Result<GpuPlane<'a>> {
        let pipelines = &self.filters.pipelines;
        let params = Params {
            channel: channel.get_shader_code(),
            ..self.create_params()
        };
        self.apply_filter(
            &pipelines.channel,
            params,
            1,
            &[&pixels.0],
            "Extract channel",
        )
        .await
        .map(GpuPlane)
    }

    /// Blur a plane with a separable Gaussian whose radius is three standard deviations,
    /// clamping samples to the plane's edges.
    pub(crate) async fn blur_gaussian(
        &mut self,
        plane: &GpuPlane<'_>,
        sigma: f32,
    ) -> Result<GpuPlane<'a>> {
        ensure!(
            sigma.is_finite() && (0.1..=64.0).contains(&sigma),
            "Sigma must be between 0.1 and 64"
        );
        let kernel = GaussianKernel::new(sigma)?;
        let filters = self.filters;
        let weights = filters
            .gpu
            .create_pooled_buffer_init(
                "Gaussian weights",
                bytemuck::cast_slice(&kernel.weights),
                BufferUsages::STORAGE,
            )
            .await?;
        let params = Params {
            radius: kernel.radius,
            ..self.create_params()
        };
        let rows = self
            .apply_filter(
                &filters.pipelines.gaussian_rows,
                params,
                1,
                &[&plane.0, &weights],
                "Gaussian rows",
            )
            .await?;
        self.apply_filter(
            &filters.pipelines.gaussian_columns,
            params,
            1,
            &[&rows, &weights],
            "Gaussian columns",
        )
        .await
        .map(GpuPlane)
    }

    /// Compute the Sobel gradient magnitude of a plane.
    pub(crate) async fn compute_sobel(&mut self, plane: &GpuPlane<'_>) -> Result<GpuPlane<'a>> {
        let pipelines = &self.filters.pipelines;
        let params = self.create_params();
        self.apply_filter(&pipelines.sobel, params, 1, &[&plane.0], "Sobel")
            .await
            .map(GpuPlane)
    }

    /// Compute both signed Hessian eigenvalues of a plane, larger first, in one pass.
    pub(crate) async fn compute_hessian_eigenvalues(
        &mut self,
        plane: &GpuPlane<'_>,
    ) -> Result<GpuPlanes<'a>> {
        let pipelines = &self.filters.pipelines;
        let params = self.create_params();
        self.apply_filter(&pipelines.hessian, params, 2, &[&plane.0], "Hessian")
            .await
            .map(GpuPlanes)
    }

    /// Subtract the large-scale Gaussian response from the small-scale one, keeping the sign.
    pub(crate) async fn subtract(
        &mut self,
        small: &GpuPlane<'_>,
        large: &GpuPlane<'_>,
    ) -> Result<GpuPlane<'a>> {
        let pipelines = &self.filters.pipelines;
        let params = self.create_params();
        self.apply_filter(
            &pipelines.difference,
            params,
            1,
            &[&small.0, &large.0],
            "Difference of Gaussians",
        )
        .await
        .map(GpuPlane)
    }

    /// Compute the six membrane projection planes of a plane in one pass.
    pub(crate) async fn project_membranes(
        &mut self,
        plane: &GpuPlane<'_>,
    ) -> Result<GpuPlanes<'a>> {
        let filters = self.filters;
        let kernels = filters
            .gpu
            .create_pooled_buffer_init(
                "Membrane kernels",
                bytemuck::cast_slice(&filters.membrane_kernels),
                BufferUsages::STORAGE,
            )
            .await?;
        let params = self.create_params();
        self.apply_filter(
            &filters.pipelines.membrane,
            params,
            MEMBRANE_PLANES,
            &[&plane.0, &kernels],
            "Membrane projections",
        )
        .await
        .map(GpuPlanes)
    }

    /// Quantize a plane to 8-bit gray pixels as `(v * 255).clamp(0, 255).round()`, keeping the
    /// alpha of `alpha_source`.
    pub(crate) async fn pack_gray_pixels(
        &mut self,
        plane: &GpuPlane<'_>,
        alpha_source: &GpuPixels<'_>,
    ) -> Result<ReadbackBuffer<'a>> {
        let pipelines = &self.filters.pipelines;
        let params = self.create_params();
        self.apply_filter(
            &pipelines.pack_gray,
            params,
            1,
            &[&alpha_source.0, &plane.0],
            "Pack gray pixels",
        )
        .await
    }
}

/// Build rotated line-kernel offsets for the membrane projection filters.
fn create_membrane_kernels() -> Vec<f32> {
    let mut kernels = Vec::new();
    for angle in 0..30 {
        let (sin, cos) = (-f64::from(angle) * 6.0).to_radians().sin_cos();
        let mut offsets = Vec::new();
        let mut count = 0.0;
        for y in -9i16..=9 {
            for x in -9i16..=9 {
                let source_x = f64::mul_add(f64::from(y), -sin, f64::from(x) * cos) + 9.0;
                let source_y = f64::mul_add(f64::from(y), cos, f64::from(x) * sin) + 9.0;
                if (8.5..9.5).contains(&source_x) && (-0.01..19.0).contains(&source_y) {
                    offsets.extend([f32::from(x), f32::from(y)]);
                    count += 1.0;
                }
            }
        }
        kernels.push(count);
        kernels.extend(offsets);
    }
    kernels
}
