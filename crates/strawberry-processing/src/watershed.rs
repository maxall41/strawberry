use anyhow::{Result, anyhow, ensure};
use image::RgbaImage;
use std::cmp::Ordering;
use std::sync::Arc;
use std::{borrow::Cow, collections::BinaryHeap};

use super::{
    GpuImageProcessor, PooledBuffer, ReadbackBuffer, buffer_size, pixel_count,
    tiling::{TileConfig, TileGrid, extract_rgba_tile, merge_rgba_tiles},
};

const GRAYSCALE_THRESHOLD: f32 = 0.5;
const IN_QUEUE_MARKER: u32 = u32::MAX;

/// The jump-flood seed buffers store one `vec2<i32>` per pixel, the largest buffers in the watershed.
const SEED_BYTES_PER_PIXEL: u64 = 8;

/// The smallest tile overlap. Jump flooding can carry a seed across a whole tile, so no overlap
/// makes tiles exact; this keeps seams as far from tile cores as the overlap every tool once used.
const MIN_TILE_OVERLAP: usize = 16;

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct WatershedUniforms {
    width: u32,
    height: u32,
    sigma: f32,
    min_distance: u32,
}

/// GPU-accelerated watershed segmentation processor.
pub struct GpuWatershed {
    peak_pipelines: PeakPipelines,
    distance_pipelines: DistancePipelines,
    gpu: Arc<GpuImageProcessor>,
}

/// Pipelines that blur the distance map and mark its local maxima.
struct PeakPipelines {
    blur: wgpu::ComputePipeline,
    peaks: wgpu::ComputePipeline,
}

/// Jump-flood distance-transform pipelines sharing one bind group layout.
struct DistancePipelines {
    init: wgpu::ComputePipeline,
    jump: wgpu::ComputePipeline,
    finalize: wgpu::ComputePipeline,
}

impl GpuWatershed {
    /// # Errors
    /// Returns an error if GPU resources cannot be initialized.
    pub async fn new(gpu: Arc<GpuImageProcessor>) -> Result<Self> {
        Ok(Self {
            peak_pipelines: Self::create_peak_pipelines(&gpu).await?,
            distance_pipelines: Self::create_distance_pipelines(&gpu).await?,
            gpu,
        })
    }

    /// Create the GPU pipelines that blur distances and locate watershed markers.
    async fn create_peak_pipelines(gpu: &GpuImageProcessor) -> Result<PeakPipelines> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Watershed Shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "shaders/watershed.wgsl"
                ))),
            })
            .await?;

        Ok(PeakPipelines {
            blur: gpu
                .create_entry_point_pipeline(
                    &shader,
                    None,
                    "blur_distances",
                    "Watershed Blur Pipeline",
                )
                .await?,
            peaks: gpu
                .create_entry_point_pipeline(&shader, None, "find_peaks", "Watershed Peak Pipeline")
                .await?,
        })
    }

    /// Create the initialization, propagation, and output pipelines for distance transforms.
    async fn create_distance_pipelines(gpu: &GpuImageProcessor) -> Result<DistancePipelines> {
        let shader = gpu
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Distance Transform Shader"),
                source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(include_str!(
                    "shaders/distance_transform.wgsl"
                ))),
            })
            .await?;

        let read_only = wgpu::BufferBindingType::Storage { read_only: true };
        let writable = wgpu::BufferBindingType::Storage { read_only: false };
        let pipeline_layout = gpu
            .create_buffer_pipeline_layout(
                "Distance Transform Layout",
                &[
                    wgpu::BufferBindingType::Uniform,
                    read_only,
                    writable,
                    read_only,
                    writable,
                ],
            )
            .await?;

        let create_pipeline = async |entry_point: &str, label: &str| {
            gpu.create_entry_point_pipeline(&shader, Some(&pipeline_layout), entry_point, label)
                .await
        };

        Ok(DistancePipelines {
            init: create_pipeline("init_seeds", "Distance Init Pipeline").await?,
            jump: create_pipeline("jump_flood", "Distance Jump Pipeline").await?,
            finalize: create_pipeline("finalize_distances", "Distance Final Pipeline").await?,
        })
    }

    /// # Errors
    /// Returns an error if image sizes overflow, tile data is invalid, or GPU readback fails.
    pub async fn apply_watershed(
        &self,
        image: &RgbaImage,
        sigma: f32,
        min_distance: u32,
    ) -> Result<RgbaImage> {
        let (width, height) = image.dimensions();
        let tile_grid = TileGrid::new_with_overlap_if_needed(
            width,
            height,
            TileConfig::from_limits(&self.gpu.device.limits(), SEED_BYTES_PER_PIXEL),
            get_peak_search_reach(sigma, min_distance)?.max(MIN_TILE_OVERLAP),
        )?;

        match tile_grid {
            Some(tile_grid) => {
                self.apply_watershed_tiled(image, &tile_grid, sigma, min_distance)
                    .await
            }
            None => {
                self.apply_watershed_single(image, sigma, min_distance)
                    .await
            }
        }
    }

    /// Find distance peaks and flood their regions to segment a single image.
    async fn apply_watershed_single(
        &self,
        image: &RgbaImage,
        sigma: f32,
        min_distance: u32,
    ) -> Result<RgbaImage> {
        let (width, height) = image.dimensions();

        let mask = Self::to_binary_mask(image);
        let mut grid = self
            .build_flood_grid(&mask, width, height, sigma, min_distance)
            .await?;
        grid.flood_basins()?;
        grid.to_rgba_image()
    }

    /// Segment overlapping image tiles and merge their core regions.
    async fn apply_watershed_tiled(
        &self,
        image: &RgbaImage,
        tile_grid: &TileGrid,
        sigma: f32,
        min_distance: u32,
    ) -> Result<RgbaImage> {
        let (full_width, full_height) = image.dimensions();
        let mut processed_tiles = Vec::new();

        for tile_info in &tile_grid.tiles {
            let tile_image = extract_rgba_tile(image, tile_info)?;
            let processed_tile = self
                .apply_watershed_single(&tile_image, sigma, min_distance)
                .await?;
            processed_tiles.push((tile_info.clone(), processed_tile));
        }

        merge_rgba_tiles(&processed_tiles, full_width, full_height)
    }

    /// Threshold BGRA luminance into a foreground mask of ones and zeros for the GPU.
    fn to_binary_mask(image: &RgbaImage) -> Vec<u32> {
        image
            .pixels()
            .map(|pixel| {
                // Pipeline images are BGRA internally.
                let gray = 0.114f32.mul_add(
                    f32::from(pixel[0]),
                    0.587f32.mul_add(f32::from(pixel[1]), 0.299 * f32::from(pixel[2])),
                ) / 255.0;
                u32::from(gray > GRAYSCALE_THRESHOLD)
            })
            .collect()
    }

    /// Compute distances and peak markers in one GPU submission, then build the grid that the
    /// basins flood from them.
    async fn build_flood_grid(
        &self,
        mask: &[u32],
        width: u32,
        height: u32,
        sigma: f32,
        min_distance: u32,
    ) -> Result<FloodGrid> {
        let buffers = self.create_watershed_buffers(mask, width, height).await?;
        let mut encoder = self
            .gpu
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Watershed Encoder"),
            })
            .await?;

        self.encode_distance_transform(&mut encoder, &buffers)
            .await?;
        self.encode_peak_search(&mut encoder, &buffers, sigma, min_distance)
            .await?;

        let readback = self
            .gpu
            .submit_for_readback(encoder, &[&buffers.distance, &buffers.markers])
            .await?;
        let [distance_bits, markers] =
            <[Vec<u32>; 2]>::try_from(self.gpu.read_back_outputs(readback).await?)
                .map_err(|_| anyhow!("Watershed readback does not hold distances and markers"))?;
        FloodGrid::from_maps(&distance_bits, &markers, width, height)
    }

    /// Take the mask, seed, distance, blur, and marker buffers for one image from the pool.
    async fn create_watershed_buffers(
        &self,
        mask: &[u32],
        width: u32,
        height: u32,
    ) -> Result<WatershedBuffers<'_>> {
        let pixel_count = pixel_count(width, height)?;
        let seeds_size = buffer_size(pixel_count, SEED_BYTES_PER_PIXEL)?;
        let plane_size = buffer_size(pixel_count, 4)?;
        Ok(WatershedBuffers {
            width,
            height,
            binary: self
                .gpu
                .create_pooled_buffer_init(
                    "Binary Buffer",
                    bytemuck::cast_slice(mask),
                    wgpu::BufferUsages::STORAGE,
                )
                .await?,
            seeds_a: self
                .gpu
                .create_scratch_buffer("Seeds Buffer A", seeds_size)
                .await?,
            seeds_b: self
                .gpu
                .create_scratch_buffer("Seeds Buffer B", seeds_size)
                .await?,
            distance: self
                .gpu
                .create_readback_buffer("Distance Buffer", plane_size)
                .await?,
            blurred: self
                .gpu
                .create_scratch_buffer("Blurred Distance Buffer", plane_size)
                .await?,
            markers: self
                .gpu
                .create_readback_buffer("Marker Buffer", plane_size)
                .await?,
        })
    }

    /// Encode seed initialization, every jump-flood step, and the final distance conversion.
    async fn encode_distance_transform(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        buffers: &WatershedBuffers<'_>,
    ) -> Result<()> {
        let pipelines = &self.distance_pipelines;
        self.encode_distance_pass(
            encoder,
            &pipelines.init,
            buffers,
            &buffers.seeds_b,
            &buffers.seeds_a,
            0,
        )
        .await?;

        let max_dimension = buffers.width.max(buffers.height);
        let mut step_size = max_dimension.next_power_of_two() / 2;
        let mut seeds_are_in_a = true;

        while step_size >= 1 {
            let (seeds_input, seeds_output) = if seeds_are_in_a {
                (&buffers.seeds_a, &buffers.seeds_b)
            } else {
                (&buffers.seeds_b, &buffers.seeds_a)
            };
            self.encode_distance_pass(
                encoder,
                &pipelines.jump,
                buffers,
                seeds_input,
                seeds_output,
                step_size,
            )
            .await?;
            seeds_are_in_a = !seeds_are_in_a;
            step_size /= 2;
        }

        let (final_seeds, scratch_seeds) = if seeds_are_in_a {
            (&buffers.seeds_a, &buffers.seeds_b)
        } else {
            (&buffers.seeds_b, &buffers.seeds_a)
        };
        self.encode_distance_pass(
            encoder,
            &pipelines.finalize,
            buffers,
            final_seeds,
            scratch_seeds,
            0,
        )
        .await
    }

    /// Bind distance-transform resources and encode one propagation or conversion pass.
    async fn encode_distance_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        buffers: &WatershedBuffers<'_>,
        seeds_input: &wgpu::Buffer,
        seeds_output: &wgpu::Buffer,
        step_size: u32,
    ) -> Result<()> {
        let uniforms = [buffers.width, buffers.height, step_size, 0];
        // Dropping this before submission is safe: the pool holds back buffers returned while
        // an encoder is open, so a later pass cannot overwrite this pass's step size.
        let uniform_buffer = self.gpu.create_uniform_buffer(&uniforms).await?;

        let bind_group = self
            .gpu
            .create_buffer_bind_group(
                pipeline,
                &[
                    &uniform_buffer,
                    seeds_input,
                    seeds_output,
                    &buffers.binary,
                    &buffers.distance,
                ],
                "Distance Transform Bind Group",
            )
            .await?;

        self.gpu
            .dispatch_compute_with_encoder(
                encoder,
                pipeline,
                &bind_group,
                buffers.width,
                buffers.height,
                "Distance Transform Pass",
            )
            .await
    }

    /// Encode the blur and peak passes that turn the distance map into watershed markers.
    async fn encode_peak_search(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        buffers: &WatershedBuffers<'_>,
        sigma: f32,
        min_distance: u32,
    ) -> Result<()> {
        let uniform_buffer = self
            .gpu
            .create_uniform_buffer(&WatershedUniforms {
                width: buffers.width,
                height: buffers.height,
                sigma,
                min_distance,
            })
            .await?;
        let pipelines = &self.peak_pipelines;

        let blur_bind_group = self
            .gpu
            .create_buffer_bind_group(
                &pipelines.blur,
                &[&uniform_buffer, &buffers.distance, &buffers.blurred],
                "Watershed Blur Bind Group",
            )
            .await?;
        self.gpu
            .dispatch_compute_with_encoder(
                encoder,
                &pipelines.blur,
                &blur_bind_group,
                buffers.width,
                buffers.height,
                "Watershed Blur Pass",
            )
            .await?;

        let peak_bind_group = self
            .gpu
            .create_buffer_bind_group(
                &pipelines.peaks,
                &[
                    &uniform_buffer,
                    &buffers.distance,
                    &buffers.blurred,
                    &buffers.markers,
                ],
                "Watershed Peak Bind Group",
            )
            .await?;
        self.gpu
            .dispatch_compute_with_encoder(
                encoder,
                &pipelines.peaks,
                &peak_bind_group,
                buffers.width,
                buffers.height,
                "Watershed Peak Pass",
            )
            .await
    }
}

/// Return how far from a pixel the peak search reads: the blur radius, then `min_distance` more.
fn get_peak_search_reach(sigma: f32, min_distance: u32) -> Result<usize> {
    // The shader's `i32(sigma * 3.0)` truncates, so the radius must too.
    let blur_radius: usize = num_traits::cast((sigma * 3.0).trunc())
        .ok_or_else(|| anyhow!("Watershed sigma {sigma} is out of range"))?;
    Ok(blur_radius.saturating_add(usize::try_from(min_distance)?))
}

/// Pooled GPU buffers for one image, with the dimensions they were sized for.
struct WatershedBuffers<'a> {
    width: u32,
    height: u32,
    binary: PooledBuffer<'a>,
    seeds_a: PooledBuffer<'a>,
    seeds_b: PooledBuffer<'a>,
    distance: ReadbackBuffer<'a>,
    blurred: PooledBuffer<'a>,
    markers: ReadbackBuffer<'a>,
}

/// Label and distance of one pixel, stored together because the flood reads both per neighbor.
#[derive(Debug, Clone, Copy)]
struct FloodCell {
    label: u32,
    distance: f32,
}

// Border cells look permanently queued, so they are never flooded and never count as a
// neighboring basin; image pixels then always have eight in-bounds neighbors.
const BORDER_CELL: FloodCell = FloodCell {
    label: IN_QUEUE_MARKER,
    distance: 0.0,
};

/// Flood state of one image, surrounded by a one-cell border.
struct FloodGrid {
    cells: Vec<FloodCell>,
    width: usize,
    height: usize,
}

impl FloodGrid {
    /// Build the bordered grid from the distance map's f32 bits and the marker map.
    fn from_maps(distance_bits: &[u32], markers: &[u32], width: u32, height: u32) -> Result<Self> {
        let pixel_count = pixel_count(width, height)?;
        ensure!(
            distance_bits.len() == pixel_count && markers.len() == pixel_count,
            "Watershed readback does not match image"
        );
        let width = usize::try_from(width)?;
        let height = usize::try_from(height)?;
        ensure!(width > 0 && height > 0, "Watershed image is empty");

        let stride = Self::get_stride(width)?;
        let cell_count = height
            .checked_add(2)
            .and_then(|rows| rows.checked_mul(stride))
            .ok_or_else(|| anyhow!("Watershed grid size overflow"))?;
        let mut cells = Vec::with_capacity(cell_count);
        cells.resize(stride, BORDER_CELL);
        for (row_bits, row_markers) in distance_bits
            .chunks_exact(width)
            .zip(markers.chunks_exact(width))
        {
            cells.push(BORDER_CELL);
            cells.extend(
                row_bits
                    .iter()
                    .zip(row_markers)
                    .map(|(&bits, &label)| FloodCell {
                        label,
                        distance: f32::from_bits(bits),
                    }),
            );
            cells.push(BORDER_CELL);
        }
        cells.resize(cell_count, BORDER_CELL);
        Ok(Self {
            cells,
            width,
            height,
        })
    }

    /// Return the cell count of one grid row: the image width plus both border cells.
    fn get_stride(width: usize) -> Result<usize> {
        width
            .checked_add(2)
            .ok_or_else(|| anyhow!("Watershed grid size overflow"))
    }

    /// Return the index offsets of a cell's eight neighbors in raster order.
    fn get_neighbor_offsets(&self) -> Result<[isize; 8]> {
        const STEPS: [(isize, isize); 8] = [
            (-1, -1),
            (0, -1),
            (1, -1),
            (-1, 0),
            (1, 0),
            (-1, 1),
            (0, 1),
            (1, 1),
        ];
        let stride = isize::try_from(Self::get_stride(self.width)?)?;
        let mut offsets = [0; 8];
        for (offset, (dx, dy)) in offsets.iter_mut().zip(STEPS) {
            *offset = dy
                .checked_mul(stride)
                .and_then(|row| row.checked_add(dx))
                .ok_or_else(|| anyhow!("Watershed grid size overflow"))?;
        }
        Ok(offsets)
    }

    /// Flood marker labels by distance priority while preserving boundaries between regions.
    fn flood_basins(&mut self) -> Result<()> {
        let offsets = self.get_neighbor_offsets()?;
        let mut age_counter = 0u32;
        let mut take_next_age = || -> Result<u32> {
            age_counter = age_counter
                .checked_add(1)
                .ok_or_else(|| anyhow!("Watershed queue age overflow"))?;
            Ok(age_counter)
        };

        let mut priority_queue = BinaryHeap::new();
        for (index, cell) in self.cells.iter().enumerate() {
            if cell.label != 0 && cell.label != IN_QUEUE_MARKER {
                priority_queue.push(QueueItem::new(
                    cell.distance,
                    take_next_age()?,
                    index,
                    cell.label,
                )?);
            }
        }

        while let Some(current) = priority_queue.pop() {
            let index = usize::try_from(current.index)?;
            // Queued cells are image pixels, so the border keeps every neighbor inside the grid.
            let neighbors = offsets.map(|offset| index.wrapping_add_signed(offset));
            let touches_other_basin = self.touches_other_basin(&neighbors, current.source);
            let cell = self
                .cells
                .get_mut(index)
                .ok_or_else(|| anyhow!("Invalid watershed queue index"))?;
            if touches_other_basin {
                cell.label = 0;
                continue;
            }
            cell.label = current.source;

            for neighbor in neighbors {
                let cell = self
                    .cells
                    .get_mut(neighbor)
                    .ok_or_else(|| anyhow!("Invalid watershed neighbor"))?;
                if cell.label == 0 && cell.distance > 0.0 {
                    cell.label = IN_QUEUE_MARKER;
                    priority_queue.push(QueueItem::new(
                        cell.distance,
                        take_next_age()?,
                        neighbor,
                        current.source,
                    )?);
                }
            }
        }
        Ok(())
    }

    /// Return whether any of the given cells is already settled in a basin other than `source`.
    fn touches_other_basin(&self, neighbors: &[usize], source: u32) -> bool {
        neighbors
            .iter()
            .filter_map(|&neighbor| self.cells.get(neighbor))
            .any(|cell| cell.label != 0 && cell.label != IN_QUEUE_MARKER && cell.label != source)
    }

    /// Render flooded pixels as opaque white and boundaries and background as opaque black.
    fn to_rgba_image(&self) -> Result<RgbaImage> {
        let stride = Self::get_stride(self.width)?;
        let mut result = RgbaImage::new(u32::try_from(self.width)?, u32::try_from(self.height)?);
        let rows = self.cells.chunks_exact(stride).skip(1);
        for (pixels, cells) in result.rows_mut().zip(rows) {
            for (pixel, cell) in pixels.zip(cells.iter().skip(1)) {
                *pixel = if cell.label == 0 || cell.label == IN_QUEUE_MARKER {
                    image::Rgba([0, 0, 0, 255])
                } else {
                    image::Rgba([255, 255, 255, 255])
                };
            }
        }
        Ok(result)
    }
}

/// Watershed heap entry ordered only by its packed distance and age key.
#[derive(Debug, Clone, Copy)]
struct QueueItem {
    key: u64,
    index: u32,
    source: u32,
}

impl QueueItem {
    /// Pack a distance and insertion age so larger distances, then older entries, pop first.
    fn new(distance: f32, age: u32, index: usize, source: u32) -> Result<Self> {
        ensure!(
            distance.is_finite() && distance > 0.0,
            "Watershed distance {distance} is not finite and positive"
        );
        Ok(Self {
            key: (u64::from(distance.to_bits()) << 32) | u64::from(!age),
            index: u32::try_from(index)?,
            source,
        })
    }
}

impl PartialEq for QueueItem {
    /// Compare queue entries by distance value and insertion age.
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for QueueItem {}

impl PartialOrd for QueueItem {
    /// Compare entries using watershed priority and insertion age.
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueItem {
    /// Prioritize larger distance values, breaking ties in favor of older entries.
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}
