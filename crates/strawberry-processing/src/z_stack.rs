use std::{borrow::Cow, mem::size_of, sync::Arc};

use anyhow::{Result, anyhow, ensure};
use bytemuck::{Pod, Zeroable, bytes_of};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use wgpu::{
    BufferDescriptor, BufferUsages, CommandEncoderDescriptor, ComputePipeline,
    ComputePipelineDescriptor, PipelineCompilationOptions, ShaderModuleDescriptor, ShaderSource,
};

use super::{
    GpuImageProcessor, buffer_size, pixel_count,
    tiling::{TileConfig, TileGrid, TileInfo, extract_rgba_tile, merge_rgba_tiles},
};

mod wavelet;

/// How a series of aligned focal planes is reduced to one image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZStackMethod {
    Sobel,
    Average,
    #[default]
    Max,
    Wavelet,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ProjectionUniforms {
    width: u32,
    height: u32,
    method: u32,
    slice_index: u32,
    slice_count: u32,
    _padding: [u32; 3],
}

pub struct ZStackProcessor {
    gpu: Arc<GpuImageProcessor>,
    projection: ComputePipeline,
}

impl ZStackProcessor {
    /// Initialize the compute pipeline shared by the intensity and Sobel projections.
    ///
    /// # Errors
    /// Returns an error if the GPU pipeline cannot be created.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        let shader = gpu
            .create_shader_module(ShaderModuleDescriptor {
                label: Some("Z Stack Shader"),
                source: ShaderSource::Wgsl(Cow::Borrowed(concat!(
                    include_str!("shaders/sobel_math.wgsl"),
                    include_str!("shaders/z_stack.wgsl"),
                ))),
            })
            .await?;
        let projection = gpu
            .create_compute_pipeline(&ComputePipelineDescriptor {
                label: Some("Z Stack Projection"),
                layout: None,
                module: &shader,
                entry_point: Some("main"),
                compilation_options: PipelineCompilationOptions::default(),
                cache: None,
            })
            .await?;
        Ok(Self { gpu, projection })
    }

    /// Combine aligned BGRA planes into one BGRA image.
    ///
    /// # Errors
    /// Returns an error for empty stacks, mismatched image sizes, or processing failures.
    pub async fn project(
        &self,
        planes: &[Arc<RgbaImage>],
        method: ZStackMethod,
    ) -> Result<RgbaImage> {
        let first = planes
            .first()
            .ok_or_else(|| anyhow!("Z stack is empty"))?
            .as_ref();
        let (width, height) = first.dimensions();
        ensure!(width > 0 && height > 0, "Z stack contains an empty image");
        ensure!(
            planes
                .iter()
                .all(|plane| plane.dimensions() == (width, height)),
            "All slices in a Z stack must have the same image dimensions"
        );
        if planes.len() == 1 {
            return Ok(first.clone());
        }

        let shader_method = match method {
            ZStackMethod::Sobel => 0,
            ZStackMethod::Average => 1,
            ZStackMethod::Max => 2,
            ZStackMethod::Wavelet => return wavelet::fuse(planes, first),
        };
        let slice_count = u32::try_from(planes.len())?;
        if method == ZStackMethod::Average {
            ensure!(
                slice_count <= u32::MAX / 256,
                "Z stack is too deep to average"
            );
        }

        let mut config = TileConfig::from_limits(&self.gpu.device.limits());
        if method == ZStackMethod::Average {
            // The average accumulator uses 16 bytes per pixel; leave margin for tiling overhead.
            config.max_tile_pixels = config
                .max_tile_pixels
                .min(TileConfig::default().max_tile_pixels)
                / 4;
        }
        config.overlap = usize::from(method == ZStackMethod::Sobel);
        let uniforms = ProjectionUniforms {
            width,
            height,
            method: shader_method,
            slice_index: 0,
            slice_count,
            _padding: [0; 3],
        };
        if !TileGrid::needs_tiling(width, height, &config) {
            return self.project_on_gpu(planes, None, method, uniforms).await;
        }

        let mut tiles = Vec::new();
        for tile in TileGrid::new(width, height, &config).tiles {
            let result = self
                .project_on_gpu(
                    planes,
                    Some(&tile),
                    method,
                    ProjectionUniforms {
                        width: tile.width,
                        height: tile.height,
                        ..uniforms
                    },
                )
                .await?;
            tiles.push((tile, result));
        }
        merge_rgba_tiles(&tiles, width, height)
    }

    /// Accumulate the projection one slice at a time and read back only the projected plane.
    async fn project_on_gpu(
        &self,
        planes: &[Arc<RgbaImage>],
        tile: Option<&TileInfo>,
        method: ZStackMethod,
        mut uniforms: ProjectionUniforms,
    ) -> Result<RgbaImage> {
        let count = pixel_count(uniforms.width, uniforms.height)?;
        let input = self
            .gpu
            .create_buffer(&BufferDescriptor {
                label: Some("Z Stack Input"),
                size: buffer_size(count, 4)?,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
            .await?;
        let parameters = self
            .gpu
            .create_buffer(&BufferDescriptor {
                label: Some("Z Stack Uniforms"),
                size: u64::try_from(size_of::<ProjectionUniforms>())?,
                usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
            .await?;
        let output = self.gpu.create_output_buffer(count).await?;
        let staging = self.gpu.create_staging_buffer(count).await?;
        let accumulator_size = match method {
            ZStackMethod::Average => buffer_size(count, 16)?,
            ZStackMethod::Sobel => buffer_size(count, 4)?,
            ZStackMethod::Max | ZStackMethod::Wavelet => 4,
        };
        let accumulator = self
            .gpu
            .create_buffer(&BufferDescriptor {
                label: Some("Z Stack Accumulator"),
                size: accumulator_size,
                usage: BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
            .await?;
        let bindings = self
            .gpu
            .create_buffer_bind_group(
                &self.projection,
                &[&parameters, &input, &output, &accumulator],
                "Z Stack Bind Group",
            )
            .await?;

        for (index, plane) in planes.iter().enumerate() {
            let plane = plane.as_ref();
            let tile_image = tile
                .map(|tile| extract_rgba_tile(plane, tile))
                .transpose()?;
            let slice_image = tile_image.as_ref().unwrap_or(plane);
            self.gpu
                .write_buffer(&input, 0, slice_image.as_raw(), "Upload Z Stack Slice")
                .await?;
            uniforms.slice_index = u32::try_from(index)?;
            self.gpu
                .write_buffer(
                    &parameters,
                    0,
                    bytes_of(&uniforms),
                    "Upload Z Stack Uniforms",
                )
                .await?;
            let mut encoder = self
                .gpu
                .create_command_encoder(&CommandEncoderDescriptor {
                    label: Some("Z Stack Encoder"),
                })
                .await?;
            self.gpu
                .dispatch_compute_with_encoder(
                    &mut encoder,
                    &self.projection,
                    &bindings,
                    uniforms.width,
                    uniforms.height,
                    "Z Stack Pass",
                )
                .await?;
            self.gpu.submit(encoder).await?;
        }

        self.gpu
            .read_buffer_to_image(&output, &staging, uniforms.width, uniforms.height, count)
            .await
    }
}
