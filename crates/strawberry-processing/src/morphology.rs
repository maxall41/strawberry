use std::{
    borrow::{Borrow, Cow},
    sync::Arc,
};

use anyhow::Result;
use image::RgbaImage;
use serde::{Deserialize, Serialize};

use super::{
    EncodedImage, GpuImageProcessor, ImageOperation, TrackedEncoder, WorkgroupGrid, buffer_size,
    pixel_count,
};

/// Pixels covered by one row-pass workgroup; must match `ROW_SEGMENT` in morphology.wgsl.
const ROW_SEGMENT: u32 = 256;
/// Columns covered by one column-pass workgroup; must match `select_column_extrema` in
/// morphology.wgsl.
const COLUMN_GROUP_WIDTH: u32 = 64;
/// Bytes per row extremum: its luminance followed by its packed pixel.
const CANDIDATE_BYTES: u64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MorphologyOperation {
    #[default]
    Dilation,
    Erosion,
    Opening,
    Closing,
}

impl MorphologyOperation {
    /// Return the steps this operation applies, in order.
    const fn get_steps(self) -> MorphologySteps {
        match self {
            Self::Dilation => MorphologySteps {
                first: MorphologyStep::Dilate,
                then: None,
            },
            Self::Erosion => MorphologySteps {
                first: MorphologyStep::Erode,
                then: None,
            },
            Self::Opening => MorphologySteps {
                first: MorphologyStep::Erode,
                then: Some(MorphologyStep::Dilate),
            },
            Self::Closing => MorphologySteps {
                first: MorphologyStep::Dilate,
                then: Some(MorphologyStep::Erode),
            },
        }
    }
}

/// A pass that replaces each pixel with the brightest or darkest pixel of its neighbourhood.
#[derive(Debug, Clone, Copy)]
enum MorphologyStep {
    Dilate,
    Erode,
}

/// The one or two steps of a morphology operation, in the order they run.
#[derive(Debug, Clone, Copy)]
struct MorphologySteps {
    first: MorphologyStep,
    then: Option<MorphologyStep>,
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct MorphologyUniforms {
    width: u32,
    height: u32,
    row_radius: u32,
    column_radius: u32,
}

/// Row and column pipelines specialised for one morphology step.
struct StepPipelines {
    rows: wgpu::ComputePipeline,
    columns: wgpu::ComputePipeline,
}

impl StepPipelines {
    /// Compile the shader's row and column passes for one step.
    async fn new(
        gpu: &GpuImageProcessor,
        shader: &wgpu::ShaderModule,
        step: MorphologyStep,
    ) -> Result<Self> {
        let erode = f64::from(u8::from(matches!(step, MorphologyStep::Erode)));
        let constants = [("ERODE", erode)];
        Ok(Self {
            rows: gpu
                .create_specialized_pipeline(
                    shader,
                    None,
                    "select_row_extrema",
                    &constants,
                    "Morphology Row Pipeline",
                )
                .await?,
            columns: gpu
                .create_specialized_pipeline(
                    shader,
                    None,
                    "select_column_extrema",
                    &constants,
                    "Morphology Column Pipeline",
                )
                .await?,
        })
    }
}

/// Buffers that one morphology step reads and writes.
#[derive(Clone, Copy)]
struct StepBuffers<'a> {
    uniforms: &'a wgpu::Buffer,
    source: &'a wgpu::Buffer,
    row_extrema: &'a wgpu::Buffer,
    destination: &'a wgpu::Buffer,
}

pub struct GpuMorphology {
    dilation: StepPipelines,
    erosion: StepPipelines,
    gpu: Arc<GpuImageProcessor>,
}

impl GpuMorphology {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Morphology Shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "shaders/morphology.wgsl"
                ))),
            })
            .await?;
        Ok(Self {
            dilation: StepPipelines::new(&gpu, &shader, MorphologyStep::Dilate).await?,
            erosion: StepPipelines::new(&gpu, &shader, MorphologyStep::Erode).await?,
            gpu,
        })
    }

    /// Replace each pixel with the brightest or darkest pixel of its `element_size` square
    /// neighbourhood, once or twice as `operation` requires.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_morphology(
        &self,
        image: &RgbaImage,
        operation: MorphologyOperation,
        element_size: u32,
    ) -> Result<RgbaImage> {
        let element = StructuringOperation {
            operation,
            element_size,
        };
        self.process_image(&element, image).await
    }

    /// Apply a morphological operation to every plane, passing each result to `deliver` in
    /// order.
    ///
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_morphology_to_planes<P: Borrow<RgbaImage> + Sync>(
        &self,
        planes: &[P],
        operation: MorphologyOperation,
        element_size: u32,
        deliver: impl FnMut(RgbaImage) + Send,
    ) -> Result<()> {
        let element = StructuringOperation {
            operation,
            element_size,
        };
        self.process_images(&element, planes, deliver).await
    }

    /// Return the pipelines that apply `step`.
    const fn get_step_pipelines(&self, step: MorphologyStep) -> &StepPipelines {
        match step {
            MorphologyStep::Dilate => &self.dilation,
            MorphologyStep::Erode => &self.erosion,
        }
    }

    /// Encode the row and column passes that apply one step from `buffers.source` to
    /// `buffers.destination`.
    async fn encode_step(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        step: MorphologyStep,
        buffers: StepBuffers<'_>,
        uniforms: &MorphologyUniforms,
    ) -> Result<()> {
        let MorphologyUniforms {
            width,
            height,
            column_radius,
            ..
        } = *uniforms;
        let pipelines = self.get_step_pipelines(step);
        let max_rows = self
            .gpu
            .device
            .limits()
            .max_compute_workgroups_per_dimension;
        let row_bind_group = self
            .gpu
            .create_buffer_bind_group(
                &pipelines.rows,
                &[buffers.uniforms, buffers.source, buffers.row_extrema],
                "Morphology Row Bind Group",
            )
            .await?;
        let column_bind_group = self
            .gpu
            .create_buffer_bind_group(
                &pipelines.columns,
                &[
                    buffers.uniforms,
                    buffers.source,
                    buffers.row_extrema,
                    buffers.destination,
                ],
                "Morphology Column Bind Group",
            )
            .await?;
        self.gpu
            .dispatch_workgroups_with_encoder(
                encoder,
                &pipelines.rows,
                &row_bind_group,
                WorkgroupGrid::new_with_folded_rows(width.div_ceil(ROW_SEGMENT), height, max_rows),
                "Morphology Row Pass",
            )
            .await?;
        self.gpu
            .dispatch_workgroups_with_encoder(
                encoder,
                &pipelines.columns,
                &column_bind_group,
                WorkgroupGrid::new_with_folded_rows(
                    width.div_ceil(COLUMN_GROUP_WIDTH),
                    height.div_ceil(column_radius.saturating_mul(2).saturating_add(1)),
                    max_rows,
                ),
                "Morphology Column Pass",
            )
            .await
    }

    // Convenience methods for specific operations
    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn dilate(&self, image: &RgbaImage, element_size: u32) -> Result<RgbaImage> {
        self.apply_morphology(image, MorphologyOperation::Dilation, element_size)
            .await
    }

    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn erode(&self, image: &RgbaImage, element_size: u32) -> Result<RgbaImage> {
        self.apply_morphology(image, MorphologyOperation::Erosion, element_size)
            .await
    }

    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn opening(&self, image: &RgbaImage, element_size: u32) -> Result<RgbaImage> {
        self.apply_morphology(image, MorphologyOperation::Opening, element_size)
            .await
    }

    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn closing(&self, image: &RgbaImage, element_size: u32) -> Result<RgbaImage> {
        self.apply_morphology(image, MorphologyOperation::Closing, element_size)
            .await
    }
}

/// A morphology operation with the side length of its square structuring element.
pub struct StructuringOperation {
    operation: MorphologyOperation,
    element_size: u32,
}

impl ImageOperation for GpuMorphology {
    type Params = StructuringOperation;
    const BYTES_PER_PIXEL: u64 = CANDIDATE_BYTES;

    /// Return the processor that compiled the morphology pipelines.
    fn get_gpu(&self) -> &GpuImageProcessor {
        &self.gpu
    }

    /// Return how far from an output pixel its inputs can lie: the element radius once per step.
    fn get_reach(&self, element: &StructuringOperation) -> Result<usize> {
        let radius = usize::try_from(element.element_size / 2)?;
        let steps = if element.operation.get_steps().then.is_some() {
            2
        } else {
            1
        };
        Ok(radius.saturating_mul(steps))
    }

    /// Record the row and column passes of every step of the operation for one image.
    async fn encode_image<'a>(
        &'a self,
        element: &StructuringOperation,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> Result<EncodedImage<'a>> {
        let (width, height) = image.dimensions();
        let pixel_count = pixel_count(width, height)?;
        let radius = element.element_size / 2;
        // Sampling clamps to the image, so a radius reaching past the far edge only adds copies
        // of edge pixels next to the originals, which select the same pixel.
        let uniforms = MorphologyUniforms {
            width,
            height,
            row_radius: radius.min(width.saturating_sub(1)),
            column_radius: radius.min(height.saturating_sub(1)),
        };

        let uniform_buffer = self.gpu.create_uniform_buffer(&uniforms).await?;
        let input_buffer = self.gpu.create_input_buffer(image).await?;
        let output_buffer = self.gpu.create_output_buffer(pixel_count).await?;
        let row_extrema_buffer = self
            .gpu
            .create_scratch_buffer(
                "Morphology Row Extrema Buffer",
                buffer_size(pixel_count, CANDIDATE_BYTES)?,
            )
            .await?;
        let buffers = StepBuffers {
            uniforms: &uniform_buffer,
            source: &input_buffer,
            row_extrema: &row_extrema_buffer,
            destination: &output_buffer,
        };

        let steps = element.operation.get_steps();
        let temp_buffer = if let Some(second) = steps.then {
            let temp_buffer = self
                .gpu
                .create_scratch_buffer("Morphology Temp Buffer", buffer_size(pixel_count, 4)?)
                .await?;
            let first_buffers = StepBuffers {
                destination: &temp_buffer,
                ..buffers
            };
            self.encode_step(encoder, steps.first, first_buffers, &uniforms)
                .await?;
            let second_buffers = StepBuffers {
                source: &temp_buffer,
                ..buffers
            };
            self.encode_step(encoder, second, second_buffers, &uniforms)
                .await?;
            Some(temp_buffer)
        } else {
            self.encode_step(encoder, steps.first, buffers, &uniforms)
                .await?;
            None
        };

        let mut bound_buffers = vec![uniform_buffer, input_buffer, row_extrema_buffer];
        bound_buffers.extend(temp_buffer);
        Ok(EncodedImage::new(
            output_buffer,
            width,
            height,
            bound_buffers,
        ))
    }
}
