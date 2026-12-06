use std::{borrow::Cow, collections::VecDeque, sync::Arc};

use anyhow::{Context, Result, anyhow, ensure};
use bytemuck::{Pod, Zeroable};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use wgpu::{
    Buffer, CommandEncoderDescriptor, ComputePipeline, ShaderModuleDescriptor, ShaderSource,
};

use super::{
    GpuImageProcessor, PendingReadback, PooledBuffer, ReadbackBuffer, TrackedEncoder, buffer_size,
    image_batch::{IMAGES_IN_FLIGHT, get_in_flight_limit},
    pixel_count,
    tiling::{TileConfig, TileGrid, TileInfo, extract_rgba_tile, merge_rgba_tiles},
};

mod wavelet;

/// Maximum slices recorded into one command buffer so two overlapping batches stay within
/// `BufferPool`'s per-key retention limit.
const MAX_SLICES_PER_BATCH: usize = 4;

/// Target memory ceiling for one command buffer's uploaded slice buffers.
const MAX_SLICE_BATCH_BYTES: u64 = 64 * 1024 * 1024;

/// Bytes per pixel of a packed BGRA slice buffer.
const PIXEL_BYTES: u64 = 4;

/// Bytes per pixel of the Sobel score accumulator (`f32`).
const SOBEL_ACCUMULATOR_BYTES: u64 = 4;

/// Bytes per pixel of the average channel-sum accumulator (`vec4<u32>`).
const AVERAGE_ACCUMULATOR_BYTES: u64 = 16;

/// How a series of aligned focal planes is reduced to one image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ZStackMethod {
    Sobel,
    Average,
    #[default]
    Max,
    Wavelet,
}

/// Projection methods executed on the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuProjectionMethod {
    Sobel,
    Average,
    Max,
}

impl GpuProjectionMethod {
    /// Return the bytes per pixel of the largest single buffer this method allocates.
    const fn get_bytes_per_pixel(self) -> u64 {
        match self {
            Self::Average => AVERAGE_ACCUMULATOR_BYTES,
            Self::Sobel | Self::Max => PIXEL_BYTES,
        }
    }

    /// Return the accumulator buffer's bytes per pixel, or `None` when no accumulator is needed.
    const fn get_accumulator_bytes_per_pixel(self) -> Option<u64> {
        match self {
            Self::Sobel => Some(SOBEL_ACCUMULATOR_BYTES),
            Self::Average => Some(AVERAGE_ACCUMULATOR_BYTES),
            Self::Max => None,
        }
    }

    /// Return how far from an output pixel the shader reads input neighbours.
    const fn get_tile_overlap(self) -> usize {
        match self {
            Self::Sobel => 1,
            Self::Average | Self::Max => 0,
        }
    }
}

/// Validated common dimensions shared by every slice of a non-empty Z stack.
#[derive(Debug, Clone, Copy)]
struct StackDimensions {
    width: u32,
    height: u32,
}

/// Non-empty stack metadata verified before projecting a lane.
struct ValidatedStack<'a> {
    first: &'a RgbaImage,
    dimensions: StackDimensions,
}

/// Shared GPU bindings and geometry for encoding slices of one projection.
struct ProjectionTarget<'a> {
    pipeline: &'a ComputePipeline,
    output: &'a Buffer,
    accumulator: Option<&'a Buffer>,
    tile: Option<&'a TileInfo>,
    dimensions: StackDimensions,
    slice_count: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ProjectionUniforms {
    width: u32,
    height: u32,
    slice_index: u32,
    slice_count: u32,
}

/// A submitted Z-stack projection whose result will be read back once its GPU work finishes.
struct SubmittedProjection<'a> {
    width: u32,
    height: u32,
    readback: PendingReadback<'a>,
    _output: ReadbackBuffer<'a>,
    _bound_buffers: Vec<PooledBuffer<'a>>,
}

pub struct ZStackProcessor {
    gpu: Arc<GpuImageProcessor>,
    sobel: ComputePipeline,
    average: ComputePipeline,
    max: ComputePipeline,
}

impl ZStackProcessor {
    /// Initialize the compute pipelines for the Sobel, average, and maximum projections.
    ///
    /// # Errors
    /// Returns an error if the GPU pipelines cannot be created.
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
        Ok(Self {
            sobel: gpu
                .create_entry_point_pipeline(&shader, None, "project_sobel", "Z Stack Sobel")
                .await?,
            average: gpu
                .create_entry_point_pipeline(&shader, None, "project_average", "Z Stack Average")
                .await?,
            max: gpu
                .create_entry_point_pipeline(&shader, None, "project_max", "Z Stack Max")
                .await?,
            gpu,
        })
    }

    /// Return the compiled compute pipeline for a GPU projection method.
    const fn get_pipeline(&self, method: GpuProjectionMethod) -> &ComputePipeline {
        match method {
            GpuProjectionMethod::Sobel => &self.sobel,
            GpuProjectionMethod::Average => &self.average,
            GpuProjectionMethod::Max => &self.max,
        }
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
        let mut result = None;
        self.project_lanes(&[planes], method, |projection| {
            result = Some(projection);
        })
        .await?;
        result.context("Z stack projection produced no image")
    }

    /// Project every Z lane in order, overlapping GPU work and readback across lanes.
    ///
    /// # Errors
    /// Returns an error for empty stacks, mismatched image sizes, or processing failures.
    pub async fn project_lanes<L: AsRef<[Arc<RgbaImage>]> + Sync>(
        &self,
        lanes: &[L],
        method: ZStackMethod,
        mut deliver: impl FnMut(RgbaImage) + Send,
    ) -> Result<()> {
        let mut in_flight = VecDeque::with_capacity(IMAGES_IN_FLIGHT);
        for lane in lanes {
            let planes = lane.as_ref();
            let validated = validate_planes(planes, method)?;
            if planes.len() == 1 {
                self.read_all_projections(&mut in_flight, &mut deliver)
                    .await?;
                deliver(validated.first.clone());
                continue;
            }
            let gpu_method = match method {
                ZStackMethod::Sobel => GpuProjectionMethod::Sobel,
                ZStackMethod::Average => GpuProjectionMethod::Average,
                ZStackMethod::Max => GpuProjectionMethod::Max,
                ZStackMethod::Wavelet => {
                    deliver(wavelet::fuse(planes, validated.first)?);
                    continue;
                }
            };
            if let Some(grid) = self.get_tile_grid(validated.dimensions, gpu_method)? {
                self.read_all_projections(&mut in_flight, &mut deliver)
                    .await?;
                deliver(
                    self.project_tiles(planes, validated.dimensions, &grid, gpu_method)
                        .await?,
                );
            } else {
                self.queue_projection(
                    planes,
                    None,
                    validated.dimensions,
                    gpu_method,
                    &mut in_flight,
                    &mut deliver,
                )
                .await?;
            }
        }
        self.read_all_projections(&mut in_flight, &mut deliver)
            .await
    }

    /// Return the tile grid when a projection exceeds GPU limits, or `None` when it fits.
    fn get_tile_grid(
        &self,
        dimensions: StackDimensions,
        method: GpuProjectionMethod,
    ) -> Result<Option<TileGrid>> {
        TileGrid::new_with_overlap_if_needed(
            dimensions.width,
            dimensions.height,
            TileConfig::from_limits(&self.gpu.device.limits(), method.get_bytes_per_pixel()),
            method.get_tile_overlap(),
        )
    }

    /// Project a large Z stack tile by tile, overlapping tiles in flight, and merge their cores.
    async fn project_tiles(
        &self,
        planes: &[Arc<RgbaImage>],
        dimensions: StackDimensions,
        grid: &TileGrid,
        method: GpuProjectionMethod,
    ) -> Result<RgbaImage> {
        let mut outputs = Vec::with_capacity(grid.tiles.len());
        let mut collect = |output| outputs.push(output);
        let mut in_flight = VecDeque::with_capacity(IMAGES_IN_FLIGHT);
        for tile in &grid.tiles {
            let tile_dimensions = StackDimensions {
                width: tile.width,
                height: tile.height,
            };
            self.queue_projection(
                planes,
                Some(tile),
                tile_dimensions,
                method,
                &mut in_flight,
                &mut collect,
            )
            .await?;
        }
        self.read_all_projections(&mut in_flight, &mut collect)
            .await?;
        let tiles: Vec<_> = grid.tiles.iter().cloned().zip(outputs).collect();
        merge_rgba_tiles(&tiles, dimensions.width, dimensions.height)
    }

    /// Submit one GPU projection after reading back enough queued projections to stay within budget.
    async fn queue_projection<'a>(
        &'a self,
        planes: &[Arc<RgbaImage>],
        tile: Option<&TileInfo>,
        dimensions: StackDimensions,
        method: GpuProjectionMethod,
        in_flight: &mut VecDeque<SubmittedProjection<'a>>,
        deliver: &mut (impl FnMut(RgbaImage) + Send),
    ) -> Result<()> {
        let limit = get_in_flight_limit(
            dimensions.width,
            dimensions.height,
            method.get_bytes_per_pixel(),
        );
        while in_flight.len() >= limit
            && let Some(oldest) = in_flight.pop_front()
        {
            deliver(self.read_projection(oldest).await?);
        }
        let submitted = self
            .submit_gpu_projection(planes, tile, dimensions, method)
            .await?;
        in_flight.push_back(submitted);
        Ok(())
    }

    /// Read back every queued projection in submission order.
    async fn read_all_projections(
        &self,
        in_flight: &mut VecDeque<SubmittedProjection<'_>>,
        deliver: &mut (impl FnMut(RgbaImage) + Send),
    ) -> Result<()> {
        while let Some(oldest) = in_flight.pop_front() {
            deliver(self.read_projection(oldest).await?);
        }
        Ok(())
    }

    /// Wait for one submitted projection, read back its image, and return its buffers to the pool.
    async fn read_projection(&self, submitted: SubmittedProjection<'_>) -> Result<RgbaImage> {
        let SubmittedProjection {
            width,
            height,
            readback,
            _output,
            _bound_buffers,
        } = submitted;
        self.gpu.read_back_image(readback, width, height).await
    }

    /// Accumulate a GPU projection in bounded slice batches and submit its final readback.
    async fn submit_gpu_projection<'a>(
        &'a self,
        planes: &[Arc<RgbaImage>],
        tile: Option<&TileInfo>,
        dimensions: StackDimensions,
        method: GpuProjectionMethod,
    ) -> Result<SubmittedProjection<'a>> {
        let count = pixel_count(dimensions.width, dimensions.height)?;
        let slice_count = u32::try_from(planes.len())?;
        let output = self.gpu.create_output_buffer(count).await?;
        let accumulator = match method.get_accumulator_bytes_per_pixel() {
            Some(bytes_per_pixel) => Some(
                self.gpu
                    .create_scratch_buffer(
                        "Z Stack Accumulator",
                        buffer_size(count, bytes_per_pixel)?,
                    )
                    .await?,
            ),
            None => None,
        };
        let target = ProjectionTarget {
            pipeline: self.get_pipeline(method),
            output: &output,
            accumulator: accumulator.as_deref(),
            tile,
            dimensions,
            slice_count,
        };
        let batch_size = get_slice_batch_size(dimensions.width, dimensions.height);
        let overlap_batches =
            get_in_flight_limit(dimensions.width, dimensions.height, PIXEL_BYTES) > 1;
        let chunk_count = planes.len().div_ceil(batch_size);

        let mut previous_batch_buffers = Vec::new();
        let mut slice_offset = 0usize;
        for (chunk_index, chunk) in planes.chunks(batch_size).enumerate() {
            let mut encoder = self
                .gpu
                .create_command_encoder(&CommandEncoderDescriptor {
                    label: Some("Z Stack Encoder"),
                })
                .await?;
            let mut batch_buffers = self
                .encode_slice_batch(&mut encoder, &target, chunk, slice_offset)
                .await?;
            slice_offset = slice_offset.saturating_add(chunk.len());
            if chunk_index.saturating_add(1) == chunk_count {
                let readback = self.gpu.submit_for_readback(encoder, &[&output]).await?;
                drop(previous_batch_buffers);
                if let Some(accumulator) = accumulator {
                    batch_buffers.push(accumulator);
                }
                return Ok(SubmittedProjection {
                    width: dimensions.width,
                    height: dimensions.height,
                    readback,
                    _output: output,
                    _bound_buffers: batch_buffers,
                });
            }
            self.gpu.submit(encoder).await?;
            if overlap_batches {
                previous_batch_buffers = batch_buffers;
            }
        }
        Err(anyhow!("Z stack is empty"))
    }

    /// Upload and record compute passes for one batch of slices into `encoder`.
    async fn encode_slice_batch<'a>(
        &'a self,
        encoder: &mut TrackedEncoder<'a>,
        target: &ProjectionTarget<'_>,
        chunk: &[Arc<RgbaImage>],
        slice_offset: usize,
    ) -> Result<Vec<PooledBuffer<'a>>> {
        let mut batch_buffers = Vec::with_capacity(chunk.len().saturating_mul(2));
        for (offset, plane) in chunk.iter().enumerate() {
            let plane = plane.as_ref();
            let tile_image = target
                .tile
                .map(|tile| extract_rgba_tile(plane, tile))
                .transpose()?;
            let slice_image = tile_image.as_ref().unwrap_or(plane);
            let input = self.gpu.create_input_buffer(slice_image).await?;
            let uniforms = ProjectionUniforms {
                width: target.dimensions.width,
                height: target.dimensions.height,
                slice_index: u32::try_from(slice_offset.saturating_add(offset))?,
                slice_count: target.slice_count,
            };
            let parameters = self.gpu.create_uniform_buffer(&uniforms).await?;
            let bindings = match target.accumulator {
                Some(accumulator) => {
                    self.gpu
                        .create_buffer_bind_group(
                            target.pipeline,
                            &[&parameters, &input, target.output, accumulator],
                            "Z Stack Bind Group",
                        )
                        .await?
                }
                None => {
                    self.gpu
                        .create_buffer_bind_group(
                            target.pipeline,
                            &[&parameters, &input, target.output],
                            "Z Stack Bind Group",
                        )
                        .await?
                }
            };
            self.gpu
                .dispatch_compute_with_encoder(
                    encoder,
                    target.pipeline,
                    &bindings,
                    target.dimensions.width,
                    target.dimensions.height,
                    "Z Stack Pass",
                )
                .await?;
            batch_buffers.push(input);
            batch_buffers.push(parameters);
        }
        Ok(batch_buffers)
    }
}

/// Validate stack non-emptiness, matching plane dimensions, and method-specific depth limits.
fn validate_planes(planes: &[Arc<RgbaImage>], method: ZStackMethod) -> Result<ValidatedStack<'_>> {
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
    let slice_count = u32::try_from(planes.len())?;
    if method == ZStackMethod::Average {
        ensure!(
            slice_count <= u32::MAX / 256,
            "Z stack is too deep to average"
        );
    }
    Ok(ValidatedStack {
        first,
        dimensions: StackDimensions { width, height },
    })
}

/// Choose how many slices to batch into one command buffer within the slice memory budget.
fn get_slice_batch_size(width: u32, height: u32) -> usize {
    let slice_bytes = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(PIXEL_BYTES);
    let by_memory = usize::try_from(
        MAX_SLICE_BATCH_BYTES
            .checked_div(slice_bytes)
            .unwrap_or(u64::MAX),
    )
    .unwrap_or(usize::MAX);
    by_memory.clamp(1, MAX_SLICES_PER_BATCH)
}
