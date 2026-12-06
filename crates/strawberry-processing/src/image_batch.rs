//! Applying one GPU operation to many images while overlapping CPU transfers with GPU work.
//!
//! Each image's commands are submitted as soon as they are recorded, and an image is read back
//! only once the next has been submitted, so the GPU computes one image while the CPU reads back
//! the image before it and uploads the image after it.
use std::{borrow::Borrow, collections::VecDeque, future::Future};

use anyhow::{Context, Result};
use image::RgbaImage;

use crate::{
    GpuImageProcessor, PendingReadback, PooledBuffer, ReadbackBuffer, TrackedEncoder,
    tiling::{TileConfig, TileGrid, extract_rgba_tile, merge_rgba_tiles},
};

// Each queued image holds its own buffers. A third image gains little for tools bound by CPU
// transfers and costs heavier tools memory and pool churn.
pub const IMAGES_IN_FLIGHT: usize = 2;

// Set a maximum size for all in flight images.
const MAX_OVERLAPPED_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// Return how many images of `width` × `height` with `bytes_per_pixel` may overlap in flight.
pub fn get_in_flight_limit(width: u32, height: u32, bytes_per_pixel: u64) -> usize {
    let bytes = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(bytes_per_pixel);
    if bytes > MAX_OVERLAPPED_IMAGE_BYTES {
        1
    } else {
        IMAGES_IN_FLIGHT
    }
}

/// One tool's GPU work for a single image, recorded so that a stack of images overlaps its
/// transfers with GPU work.
pub trait ImageOperation: Sync {
    /// The settings shared by every image that one call processes.
    type Params: Sync;

    /// Bytes per pixel of the largest buffer the operation allocates per image, which bounds the
    /// size of an image it processes without tiling.
    const BYTES_PER_PIXEL: u64;

    /// Return the processor that supplies the operation's buffers and runs its commands.
    fn get_gpu(&self) -> &GpuImageProcessor;

    /// Return how far from an output pixel the input pixels that determine it can lie.
    ///
    /// # Errors
    /// Returns an error if the settings give a reach that does not fit in a `usize`.
    fn get_reach(&self, params: &Self::Params) -> Result<usize>;

    /// Upload `image`, which fits GPU limits, and record the commands that compute its result.
    fn encode_image<'a>(
        &'a self,
        params: &Self::Params,
        encoder: &mut TrackedEncoder<'a>,
        image: &RgbaImage,
    ) -> impl Future<Output = Result<EncodedImage<'a>>> + Send;

    /// Apply the operation to one image.
    ///
    /// # Errors
    /// Returns an error if the image cannot be tiled or GPU processing fails.
    fn process_image(
        &self,
        params: &Self::Params,
        image: &RgbaImage,
    ) -> impl Future<Output = Result<RgbaImage>> + Send {
        async move {
            let mut result = None;
            self.process_images(params, &[image], |output| {
                result = Some(output);
            })
            .await?;
            result.context("GPU operation produced no image")
        }
    }

    /// Apply the operation to every image, passing each result to `deliver` in input order.
    ///
    /// # Errors
    /// Returns an error if an image cannot be tiled or GPU processing fails.
    fn process_images<P: Borrow<RgbaImage> + Sync>(
        &self,
        params: &Self::Params,
        images: &[P],
        mut deliver: impl FnMut(RgbaImage) + Send,
    ) -> impl Future<Output = Result<()>> + Send {
        async move {
            let mut in_flight = VecDeque::with_capacity(IMAGES_IN_FLIGHT);
            for image in images {
                let image = image.borrow();
                if let Some(grid) = get_tile_grid(self, params, image)? {
                    read_all_images(self.get_gpu(), &mut in_flight, &mut deliver).await?;
                    deliver(process_tiles(self, params, image, &grid).await?);
                } else {
                    submit_image(self, params, image, &mut in_flight, &mut deliver).await?;
                }
            }
            read_all_images(self.get_gpu(), &mut in_flight, &mut deliver).await
        }
    }
}

/// One image's recorded commands: the buffer they write its result to, and the other pooled
/// buffers they bind. Holding those buffers until the result is read back keeps later images
/// from reusing, and so waiting on, buffers that queued commands still use.
pub struct EncodedImage<'a> {
    output: ReadbackBuffer<'a>,
    width: u32,
    height: u32,
    _bound_buffers: Vec<PooledBuffer<'a>>,
}

impl<'a> EncodedImage<'a> {
    /// Pair a `width` × `height` result buffer with the other buffers its commands bind.
    pub(crate) const fn new(
        output: ReadbackBuffer<'a>,
        width: u32,
        height: u32,
        bound_buffers: Vec<PooledBuffer<'a>>,
    ) -> Self {
        Self {
            output,
            width,
            height,
            _bound_buffers: bound_buffers,
        }
    }
}

/// An image whose commands were submitted, with the readback of its result.
struct SubmittedImage<'a> {
    image: EncodedImage<'a>,
    readback: PendingReadback<'a>,
}

/// Return the tiles to process separately when `image` exceeds GPU limits, or `None` when it
/// fits.
fn get_tile_grid<O: ImageOperation + ?Sized>(
    operation: &O,
    params: &O::Params,
    image: &RgbaImage,
) -> Result<Option<TileGrid>> {
    let (width, height) = image.dimensions();
    TileGrid::new_with_overlap_if_needed(
        width,
        height,
        TileConfig::from_limits(&operation.get_gpu().device.limits(), O::BYTES_PER_PIXEL),
        operation.get_reach(params)?,
    )
}

/// Apply `operation` to each tile of an image too large for GPU limits and merge the tile cores.
async fn process_tiles<O: ImageOperation + ?Sized>(
    operation: &O,
    params: &O::Params,
    image: &RgbaImage,
    grid: &TileGrid,
) -> Result<RgbaImage> {
    let (width, height) = image.dimensions();
    println!(
        "Processing {} tiles for {width}x{height} image to fit GPU limits",
        grid.tiles.len()
    );
    let mut outputs = Vec::with_capacity(grid.tiles.len());
    let mut collect = |output| outputs.push(output);
    let mut in_flight = VecDeque::with_capacity(IMAGES_IN_FLIGHT);
    for tile in &grid.tiles {
        let tile_image = extract_rgba_tile(image, tile)?;
        submit_image(operation, params, &tile_image, &mut in_flight, &mut collect).await?;
    }
    read_all_images(operation.get_gpu(), &mut in_flight, &mut collect).await?;
    let tiles: Vec<_> = grid.tiles.iter().cloned().zip(outputs).collect();
    merge_rgba_tiles(&tiles, width, height)
}

/// Record and submit the commands for `image`, first reading back queued images to make room.
async fn submit_image<'o, O: ImageOperation + ?Sized>(
    operation: &'o O,
    params: &O::Params,
    image: &RgbaImage,
    in_flight: &mut VecDeque<SubmittedImage<'o>>,
    deliver: &mut (impl FnMut(RgbaImage) + Send),
) -> Result<()> {
    let gpu = operation.get_gpu();
    let (width, height) = image.dimensions();
    let limit = get_in_flight_limit(width, height, O::BYTES_PER_PIXEL);
    // Read back before encoding so the new image's buffers never coexist with more than
    // `limit - 1` queued images.
    while in_flight.len() >= limit
        && let Some(oldest) = in_flight.pop_front()
    {
        deliver(read_image(gpu, oldest).await?);
    }
    let mut encoder = gpu
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Image Batch Encoder"),
        })
        .await?;
    let image = operation.encode_image(params, &mut encoder, image).await?;
    let readback = gpu.submit_for_readback(encoder, &[&image.output]).await?;
    in_flight.push_back(SubmittedImage { image, readback });
    Ok(())
}

/// Read every queued image back in submission order.
async fn read_all_images(
    gpu: &GpuImageProcessor,
    in_flight: &mut VecDeque<SubmittedImage<'_>>,
    deliver: &mut (impl FnMut(RgbaImage) + Send),
) -> Result<()> {
    while let Some(oldest) = in_flight.pop_front() {
        deliver(read_image(gpu, oldest).await?);
    }
    Ok(())
}

/// Wait for one image's submission and read its result, then return its buffers to the pool.
async fn read_image(gpu: &GpuImageProcessor, submitted: SubmittedImage<'_>) -> Result<RgbaImage> {
    let SubmittedImage { image, readback } = submitted;
    gpu.read_back_image(readback, image.width, image.height)
        .await
}
