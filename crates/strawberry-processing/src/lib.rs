// wgpu auto-trait checks exceed the default compiler recursion depth.
#![recursion_limit = "256"]

use std::{
    ops::Deref,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use anyhow::{Result, anyhow};
use image::RgbaImage;

mod buffer_pool;
pub use buffer_pool::PooledBuffer;
use buffer_pool::{BufferKey, BufferPool, TrackedEncoder};

pub(crate) mod gpu_error;
mod image_batch;
mod pixel_pass;
use gpu_error::GpuErrors;
pub(crate) use image_batch::{EncodedImage, ImageOperation};

pub use gpu_error::{GpuError, GpuErrorKind};
use wgpu::{Trace, WriteOnly};

pub mod colorspace;
pub mod compositor;
pub mod contrast;
pub mod decomposer;
pub mod difference_of_gaussians;
pub mod gaussian_blur;
pub mod grayscale;
pub mod local_maxima;
pub mod morphology;
pub mod rolling_ball;
pub mod smart_tracer;
pub mod sobel;
pub mod threshold;
pub mod tiling;
pub mod watershed;
pub mod z_stack;

const IMAGE_WORKGROUP_SIDE: u32 = 8;

/// Number of workgroups a compute dispatch launches along X, Y and Z.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkgroupGrid {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) z: u32,
}

impl WorkgroupGrid {
    /// Cover `x` by `rows` workgroups, continuing past `max_per_dimension` rows along Z, so a
    /// shader finds a workgroup's row at `z * num_workgroups.y + y`.
    pub(crate) fn new_with_folded_rows(x: u32, rows: u32, max_per_dimension: u32) -> Self {
        Self {
            x,
            y: rows.min(max_per_dimension),
            z: rows.div_ceil(max_per_dimension),
        }
    }
}

pub struct GpuImageProcessor {
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    errors: GpuErrors,
    buffer_pool: BufferPool,
    memory: MemoryArchitecture,
}

/// Whether the GPU shares memory with the CPU, which decides how results are read back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MemoryArchitecture {
    Unified,
    Discrete,
}

impl MemoryArchitecture {
    /// Detect unified memory: an integrated GPU that can map storage buffers.
    fn detect(adapter: &wgpu::Adapter) -> Self {
        if adapter.get_info().device_type == wgpu::DeviceType::IntegratedGpu
            && adapter
                .features()
                .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
        {
            Self::Unified
        } else {
            Self::Discrete
        }
    }

    /// Return the device features that this architecture's buffer usages require.
    const fn get_required_features(self) -> wgpu::Features {
        match self {
            Self::Unified => wgpu::Features::MAPPABLE_PRIMARY_BUFFERS,
            Self::Discrete => wgpu::Features::empty(),
        }
    }
}

/// Calculate the image pixel count with checked dimension conversion.
pub(crate) fn pixel_count(width: u32, height: u32) -> Result<usize> {
    Ok(usize::try_from(
        u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| anyhow!("Image dimensions overflow"))?,
    )?)
}

/// Calculate a GPU buffer size, rejecting multiplication overflow.
pub(crate) fn buffer_size(pixel_count: usize, bytes_per_pixel: u64) -> Result<u64> {
    u64::try_from(pixel_count)?
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| anyhow!("GPU buffer size overflow"))
}

impl GpuImageProcessor {
    /// # Errors
    /// Returns an error if no suitable GPU adapter or device is available.
    pub async fn new() -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .map_err(|e| anyhow!("Failed to find suitable GPU adapter: {e}"))?;

        let required_limits = wgpu::Limits {
            max_storage_buffer_binding_size: adapter.limits().max_storage_buffer_binding_size,
            max_buffer_size: adapter.limits().max_buffer_size,
            ..wgpu::Limits::default()
        };
        let memory = MemoryArchitecture::detect(&adapter);

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: None,
                required_features: memory.get_required_features(),
                required_limits,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                memory_hints: wgpu::MemoryHints::default(),
                trace: Trace::Off,
            })
            .await
            .map_err(|e| anyhow!("Failed to create GPU device: {e}"))?;
        let errors = GpuErrors::new(&device);
        println!(
            "GPU Device created max_storage_buffer_binding_size: {:?}",
            device.limits().max_storage_buffer_binding_size
        );

        Ok(Self {
            device,
            queue,
            errors,
            buffer_pool: BufferPool::default(),
            memory,
        })
    }

    /// Return the next unexpected callback failure for the backend to report.
    #[must_use]
    pub fn take_uncaptured_error(&self) -> Option<GpuError> {
        self.errors.next()
    }

    /// Check whether the device can still accept work.
    ///
    /// # Errors
    /// Returns the recorded device-loss error until the application restarts.
    pub fn ensure_device_availability(&self, operation: &str) -> Result<()> {
        self.errors.check_device_availability(operation)
    }

    // The closure is deliberately synchronous: wgpu 30 error scopes are thread-local
    // and !Send. All guards are consumed before the first suspension point.
    /// Run a synchronous GPU operation and collect scoped errors before returning its result.
    pub(crate) async fn checked<T>(
        &self,
        operation: &str,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.ensure_device_availability(operation)?;
        let (result, pending) = {
            let validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let memory = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
            let internal = self.device.push_error_scope(wgpu::ErrorFilter::Internal);
            let result = work();
            (result, (internal.pop(), memory.pop(), validation.pop()))
        };
        let (internal, memory, validation) = futures::join!(pending.0, pending.1, pending.2);
        self.ensure_device_availability(operation)?;
        let failures: Vec<_> = [memory, internal, validation]
            .into_iter()
            .flatten()
            .collect();
        if let Some(first) = failures.first() {
            let mut error = GpuError::from_wgpu(operation, first);
            error.diagnostic = failures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            return Err(error.into());
        }
        result
    }

    /// Create a shader module and report GPU validation or allocation failures.
    pub(crate) async fn create_shader_module(
        &self,
        descriptor: wgpu::ShaderModuleDescriptor<'_>,
    ) -> Result<wgpu::ShaderModule> {
        let label = descriptor.label.unwrap_or("Create shader").to_owned();
        self.checked(&label, || Ok(self.device.create_shader_module(descriptor)))
            .await
    }

    /// Create a compute pipeline through the checked GPU error scopes.
    pub(crate) async fn create_compute_pipeline(
        &self,
        descriptor: &wgpu::ComputePipelineDescriptor<'_>,
    ) -> Result<wgpu::ComputePipeline> {
        self.checked(
            descriptor.label.unwrap_or("Create compute pipeline"),
            || Ok(self.device.create_compute_pipeline(descriptor)),
        )
        .await
    }

    /// Compile one entry point of `shader`, inferring its bind group layout unless `layout` is given.
    pub(crate) async fn create_entry_point_pipeline(
        &self,
        shader: &wgpu::ShaderModule,
        layout: Option<&wgpu::PipelineLayout>,
        entry_point: &str,
        label: &str,
    ) -> Result<wgpu::ComputePipeline> {
        self.create_specialized_pipeline(shader, layout, entry_point, &[], label)
            .await
    }

    /// Compile one entry point of `shader` with values for its override constants, inferring
    /// its bind group layout unless `layout` is given.
    pub(crate) async fn create_specialized_pipeline(
        &self,
        shader: &wgpu::ShaderModule,
        layout: Option<&wgpu::PipelineLayout>,
        entry_point: &str,
        constants: &[(&str, f64)],
        label: &str,
    ) -> Result<wgpu::ComputePipeline> {
        self.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout,
            module: shader,
            entry_point: Some(entry_point),
            compilation_options: wgpu::PipelineCompilationOptions {
                constants,
                ..wgpu::PipelineCompilationOptions::default()
            },
            cache: None,
        })
        .await
    }

    /// Create a pipeline layout whose single bind group holds compute-stage buffers of the
    /// given types at consecutive bindings starting at zero.
    pub(crate) async fn create_buffer_pipeline_layout(
        &self,
        label: &str,
        bindings: &[wgpu::BufferBindingType],
    ) -> Result<wgpu::PipelineLayout> {
        let entries = bindings
            .iter()
            .enumerate()
            .map(|(index, &ty)| {
                Ok(wgpu::BindGroupLayoutEntry {
                    binding: u32::try_from(index)?,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let bind_group_layout = self
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some(label),
                entries: &entries,
            })
            .await?;
        self.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        })
        .await
    }

    /// Create a bind group layout through the checked GPU error scopes.
    pub(crate) async fn create_bind_group_layout(
        &self,
        descriptor: &wgpu::BindGroupLayoutDescriptor<'_>,
    ) -> Result<wgpu::BindGroupLayout> {
        self.checked(
            descriptor.label.unwrap_or("Create bind group layout"),
            || Ok(self.device.create_bind_group_layout(descriptor)),
        )
        .await
    }

    /// Create a pipeline layout through the checked GPU error scopes.
    pub(crate) async fn create_pipeline_layout(
        &self,
        descriptor: &wgpu::PipelineLayoutDescriptor<'_>,
    ) -> Result<wgpu::PipelineLayout> {
        self.checked(descriptor.label.unwrap_or("Create pipeline layout"), || {
            Ok(self.device.create_pipeline_layout(descriptor))
        })
        .await
    }

    /// Retrieve a compute pipeline binding layout while checking GPU errors.
    pub(crate) async fn get_bind_group_layout(
        &self,
        pipeline: &wgpu::ComputePipeline,
        index: u32,
    ) -> Result<wgpu::BindGroupLayout> {
        self.checked("Get compute bindings", || {
            Ok(pipeline.get_bind_group_layout(index))
        })
        .await
    }

    /// Create a bind group through the checked GPU error scopes.
    pub(crate) async fn create_bind_group(
        &self,
        descriptor: &wgpu::BindGroupDescriptor<'_>,
    ) -> Result<wgpu::BindGroup> {
        self.checked(descriptor.label.unwrap_or("Create bind group"), || {
            Ok(self.device.create_bind_group(descriptor))
        })
        .await
    }

    /// Bind entire buffers at consecutive binding indices starting at zero.
    pub(crate) async fn create_buffer_bind_group(
        &self,
        pipeline: &wgpu::ComputePipeline,
        buffers: &[&wgpu::Buffer],
        label: &str,
    ) -> Result<wgpu::BindGroup> {
        let indexed = buffers
            .iter()
            .enumerate()
            .map(|(index, &buffer)| Ok((u32::try_from(index)?, buffer)))
            .collect::<Result<Vec<_>>>()?;
        self.create_indexed_buffer_bind_group(pipeline, &indexed, label)
            .await
    }

    /// Bind entire buffers at the given binding indices of a pipeline's first bind group, for
    /// entry points whose inferred layout uses only some of the shader's bindings.
    pub(crate) async fn create_indexed_buffer_bind_group(
        &self,
        pipeline: &wgpu::ComputePipeline,
        buffers: &[(u32, &wgpu::Buffer)],
        label: &str,
    ) -> Result<wgpu::BindGroup> {
        let layout = self.get_bind_group_layout(pipeline, 0).await?;
        let entries: Vec<_> = buffers
            .iter()
            .map(|&(binding, buffer)| wgpu::BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            })
            .collect();
        self.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &layout,
            entries: &entries,
        })
        .await
    }

    /// Allocate a GPU buffer through the checked error scopes.
    pub(crate) async fn create_buffer(
        &self,
        descriptor: &wgpu::BufferDescriptor<'_>,
    ) -> Result<wgpu::Buffer> {
        self.checked(descriptor.label.unwrap_or("Create buffer"), || {
            Ok(self.device.create_buffer(descriptor))
        })
        .await
    }

    /// Take an idle buffer with this size and usage from the pool, or allocate one.
    ///
    /// # Errors
    /// Returns an error if a new buffer cannot be allocated.
    pub(crate) async fn create_pooled_buffer(
        &self,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<PooledBuffer<'_>> {
        if let Some(buffer) = self.buffer_pool.take_idle(BufferKey { size, usage }) {
            return Ok(buffer);
        }
        let buffer = self
            .create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
            .await?;
        Ok(self.buffer_pool.lend(buffer))
    }

    /// Take a pooled storage buffer of `size` bytes that only shaders read and write.
    ///
    /// # Errors
    /// Returns an error if a new buffer cannot be allocated.
    pub(crate) async fn create_scratch_buffer(
        &self,
        label: &str,
        size: u64,
    ) -> Result<PooledBuffer<'_>> {
        self.create_pooled_buffer(label, size, wgpu::BufferUsages::STORAGE)
            .await
    }

    /// Take a pooled buffer sized for `contents`, rounded up to copy alignment, and upload them.
    ///
    /// # Errors
    /// Returns an error if the buffer cannot be allocated or the upload fails.
    pub(crate) async fn create_pooled_buffer_init(
        &self,
        label: &str,
        contents: &[u8],
        usage: wgpu::BufferUsages,
    ) -> Result<PooledBuffer<'_>> {
        let size = u64::try_from(contents.len())?
            .checked_next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            .ok_or_else(|| anyhow!("Initialized GPU buffer size overflow"))?;
        let upload = if self.memory == MemoryArchitecture::Unified
            && !usage.contains(wgpu::BufferUsages::UNIFORM)
        {
            wgpu::BufferUsages::MAP_WRITE
        } else {
            wgpu::BufferUsages::COPY_DST
        };
        let buffer = self
            .create_pooled_buffer(label, size, usage | upload)
            .await?;
        if upload == wgpu::BufferUsages::MAP_WRITE {
            self.write_mapped_buffer(label, &buffer, contents).await?;
        } else {
            self.write_queued_buffer(label, &buffer, contents).await?;
        }
        Ok(buffer)
    }

    /// Write `contents` through a mapping of the whole buffer, zeroing the rest of it.
    async fn write_mapped_buffer(
        &self,
        operation: &str,
        buffer: &wgpu::Buffer,
        contents: &[u8],
    ) -> Result<()> {
        if buffer.size() == 0 {
            return Ok(());
        }
        let _mapping = self
            .map_buffer(buffer, wgpu::MapMode::Write, GpuErrorKind::Internal, None)
            .await?;
        self.checked(operation, || {
            let mut view = buffer.slice(..).get_mapped_range_mut().map_err(|error| {
                GpuError::new(GpuErrorKind::Internal, operation, error.to_string())
            })?;
            write_zero_padded(view.slice(..), contents)
        })
        .await
    }

    /// Queue an upload of `contents` to the start of `buffer`, zeroing the rest of it.
    async fn write_queued_buffer(
        &self,
        operation: &str,
        buffer: &wgpu::Buffer,
        contents: &[u8],
    ) -> Result<()> {
        let Some(size) = wgpu::BufferSize::new(buffer.size()) else {
            return Ok(());
        };
        self.checked(operation, || {
            let mut view = self
                .queue
                .write_buffer_with(buffer, 0, size)
                .ok_or_else(|| {
                    GpuError::new(GpuErrorKind::Internal, operation, "GPU upload was rejected")
                })?;
            write_zero_padded(view.slice(..), contents)
        })
        .await
    }

    /// # Errors
    /// Returns an error if the input buffer cannot be created.
    pub async fn create_input_buffer(&self, image: &RgbaImage) -> Result<PooledBuffer<'_>> {
        self.create_pooled_buffer_init(
            "Input Image Buffer",
            image.as_raw(),
            wgpu::BufferUsages::STORAGE,
        )
        .await
    }

    /// Take a pooled storage buffer for `pixel_count` packed pixels of shader results.
    ///
    /// # Errors
    /// Returns an error if the size overflows or the output buffer cannot be created.
    pub async fn create_output_buffer(&self, pixel_count: usize) -> Result<ReadbackBuffer<'_>> {
        self.create_readback_buffer("Output Buffer", buffer_size(pixel_count, 4)?)
            .await
    }

    /// Take a pooled storage buffer of `size` bytes for shader results that the CPU reads back,
    /// mappable by the CPU itself on unified memory.
    ///
    /// # Errors
    /// Returns an error if a new buffer cannot be allocated.
    pub(crate) async fn create_readback_buffer(
        &self,
        label: &str,
        size: u64,
    ) -> Result<ReadbackBuffer<'_>> {
        let readable = match self.memory {
            MemoryArchitecture::Unified => wgpu::BufferUsages::MAP_READ,
            MemoryArchitecture::Discrete => wgpu::BufferUsages::COPY_SRC,
        };
        let buffer = self
            .create_pooled_buffer(label, size, wgpu::BufferUsages::STORAGE | readable)
            .await?;
        Ok(ReadbackBuffer(Arc::new(buffer)))
    }

    /// # Errors
    /// Returns an error if the uniform buffer cannot be created.
    pub async fn create_uniform_buffer<T: bytemuck::Pod + Sync>(
        &self,
        data: &T,
    ) -> Result<PooledBuffer<'_>> {
        self.create_pooled_buffer_init(
            "Uniform Buffer",
            bytemuck::bytes_of(data),
            wgpu::BufferUsages::UNIFORM,
        )
        .await
    }

    /// Create a command encoder through the checked GPU error scopes.
    pub(crate) async fn create_command_encoder(
        &self,
        descriptor: &wgpu::CommandEncoderDescriptor<'_>,
    ) -> Result<TrackedEncoder<'_>> {
        self.checked(descriptor.label.unwrap_or("Create command encoder"), || {
            Ok(self
                .buffer_pool
                .track_encoder(self.device.create_command_encoder(descriptor)))
        })
        .await
    }

    /// # Errors
    /// Returns an error if the compute pass cannot be encoded.
    pub async fn dispatch_compute_with_encoder(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        bind_group: &wgpu::BindGroup,
        width: u32,
        height: u32,
        pass_label: &str,
    ) -> Result<()> {
        self.dispatch_workgroups_with_encoder(
            encoder,
            pipeline,
            bind_group,
            WorkgroupGrid {
                x: width.div_ceil(IMAGE_WORKGROUP_SIDE),
                y: height.div_ceil(IMAGE_WORKGROUP_SIDE),
                z: 1,
            },
            pass_label,
        )
        .await
    }

    /// Encode a compute pass that dispatches an explicit grid of workgroups, for shaders whose
    /// workgroups are not 8 × 8 pixel tiles.
    pub(crate) async fn dispatch_workgroups_with_encoder(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        bind_group: &wgpu::BindGroup,
        workgroups: WorkgroupGrid,
        pass_label: &str,
    ) -> Result<()> {
        self.checked(pass_label, || {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(pass_label),
                timestamp_writes: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.dispatch_workgroups(workgroups.x, workgroups.y, workgroups.z);
            Ok(())
        })
        .await
    }

    /// Finish and submit encoded GPU commands while checking submission errors.
    pub(crate) async fn submit(
        &self,
        encoder: TrackedEncoder<'_>,
    ) -> Result<wgpu::SubmissionIndex> {
        self.checked("Submit GPU commands", || Ok(encoder.submit(&self.queue)))
            .await
    }

    /// Collect finished GPU work, blocking until the work `poll_type` names completes, and
    /// report polling or device errors.
    async fn poll(&self, poll_type: wgpu::PollType) -> Result<()> {
        let operation = "Wait for GPU completion";
        self.checked(operation, || {
            // wgpu's native backend panics on fatal fence errors. The checked
            // operation gives the device-loss callback diagnostic precedence.
            catch_unwind(AssertUnwindSafe(|| self.device.poll(poll_type)))
                .map_err(|panic| {
                    let message = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("GPU backend panicked during polling");
                    GpuError::new(GpuErrorKind::Polling, operation, message)
                })?
                .map_err(|error| {
                    GpuError::new(GpuErrorKind::Polling, operation, error.to_string())
                })?;
            Ok(())
        })
        .await
    }

    /// Wait until the whole buffer is mapped for host access; dropping the guard unmaps it.
    /// `submission`, when known, is the last submission that uses the buffer.
    async fn map_buffer<'a>(
        &'a self,
        buffer: &'a wgpu::Buffer,
        mode: wgpu::MapMode,
        kind: GpuErrorKind,
        submission: Option<&wgpu::SubmissionIndex>,
    ) -> Result<UnmapOnDrop<'a>> {
        let (mapping, receiver) = self
            .checked("Map GPU buffer", || {
                let mapping = UnmapOnDrop {
                    device: &self.device,
                    buffer,
                };
                let (sender, receiver) = flume::bounded(1);
                buffer.slice(..).map_async(mode, move |result| {
                    let _ = sender.try_send(result);
                });
                Ok((mapping, receiver))
            })
            .await?;

        self.poll(
            submission.map_or(wgpu::PollType::Poll, |index| wgpu::PollType::Wait {
                submission_index: Some(index.clone()),
                timeout: None,
            }),
        )
        .await?;
        let mapped = if let Ok(mapped) = receiver.try_recv() {
            mapped
        } else {
            self.poll(wgpu::PollType::wait_indefinitely()).await?;
            receiver.recv_async().await.map_err(|error| {
                GpuError::new(kind, "Receive GPU buffer mapping", error.to_string())
            })?
        };
        mapped.map_err(|error| GpuError::new(kind, "Map GPU buffer", error.to_string()))?;
        Ok(mapping)
    }

    /// Submit `encoder` so that `outputs` can be read back once it completes. On a discrete GPU
    /// the submission ends by copying each output into a staging buffer of its own.
    ///
    /// # Errors
    /// Returns an error if the staging buffer cannot be allocated or submission fails.
    pub(crate) async fn submit_for_readback<'a>(
        &'a self,
        mut encoder: TrackedEncoder<'_>,
        outputs: &[&ReadbackBuffer<'a>],
    ) -> Result<PendingReadback<'a>> {
        let results = match self.memory {
            MemoryArchitecture::Unified => {
                ReadbackResults::Mapped(outputs.iter().map(|&output| output.clone()).collect())
            }
            MemoryArchitecture::Discrete => {
                ReadbackResults::Staged(self.encode_staging_copies(&mut encoder, outputs).await?)
            }
        };
        let submission = self.submit(encoder).await?;
        Ok(PendingReadback {
            submission,
            results,
        })
    }

    /// Record a copy of each output into a new staging buffer that the CPU maps. Each output fits
    /// the buffer limits, so its copy does too, where one buffer holding them all might not.
    async fn encode_staging_copies(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        outputs: &[&ReadbackBuffer<'_>],
    ) -> Result<Vec<PooledBuffer<'_>>> {
        let mut staging_buffers = Vec::with_capacity(outputs.len());
        for output in outputs {
            let staging = self
                .create_pooled_buffer(
                    "Staging Buffer",
                    output.size(),
                    wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                )
                .await?;
            self.checked("Copy GPU readback", || {
                encoder.copy_buffer_to_buffer(output, 0, &staging, 0, output.size());
                Ok(())
            })
            .await?;
            staging_buffers.push(staging);
        }
        Ok(staging_buffers)
    }

    /// Wait for a readback's submission, then return each output's typed values in order.
    ///
    /// # Errors
    /// Returns an error if waiting, mapping, or decoding the results fails.
    pub(crate) async fn read_back_outputs<T: bytemuck::Pod + Send>(
        &self,
        readback: PendingReadback<'_>,
    ) -> Result<Vec<Vec<T>>> {
        let PendingReadback {
            submission,
            results,
        } = readback;
        let buffers: Vec<&wgpu::Buffer> = match &results {
            ReadbackResults::Mapped(outputs) => outputs.iter().map(|output| &**output).collect(),
            ReadbackResults::Staged(staging) => staging.iter().map(|buffer| &**buffer).collect(),
        };
        let mut values = Vec::with_capacity(buffers.len());
        for buffer in buffers {
            values.push(self.read_mapped_buffer(buffer, &submission).await?);
        }
        Ok(values)
    }

    /// Wait for a readback whose outputs each hold a `width` by `height` image, and return the
    /// images in order.
    ///
    /// # Errors
    /// Returns an error if GPU readback fails or an output does not hold such an image.
    pub(crate) async fn read_back_images(
        &self,
        readback: PendingReadback<'_>,
        width: u32,
        height: u32,
    ) -> Result<Vec<RgbaImage>> {
        self.read_back_outputs(readback)
            .await?
            .into_iter()
            .map(|bytes| {
                RgbaImage::from_raw(width, height, bytes)
                    .ok_or_else(|| anyhow!("Failed to create image from GPU buffer data"))
            })
            .collect()
    }

    /// Wait for a readback of one `width` by `height` image and return the image.
    ///
    /// # Errors
    /// Returns an error if GPU readback fails or the results do not hold one such image.
    pub(crate) async fn read_back_image(
        &self,
        readback: PendingReadback<'_>,
        width: u32,
        height: u32,
    ) -> Result<RgbaImage> {
        let images = self.read_back_images(readback, width, height).await?;
        let [image] = <[RgbaImage; 1]>::try_from(images)
            .map_err(|_| anyhow!("GPU readback does not hold exactly one image"))?;
        Ok(image)
    }

    /// Map a readable buffer once `submission` completes, copy its typed values, and unmap it on
    /// completion or cancellation.
    async fn read_mapped_buffer<T: bytemuck::Pod + Send>(
        &self,
        buffer: &wgpu::Buffer,
        submission: &wgpu::SubmissionIndex,
    ) -> Result<Vec<T>> {
        let _mapping = self
            .map_buffer(
                buffer,
                wgpu::MapMode::Read,
                GpuErrorKind::Readback,
                Some(submission),
            )
            .await?;
        self.checked("Read GPU buffer", || {
            let data = buffer.slice(..).get_mapped_range().map_err(|error| {
                GpuError::new(GpuErrorKind::Readback, "Read GPU buffer", error.to_string())
            })?;
            let values = bytemuck::try_cast_slice(&data).map_err(|error| {
                GpuError::new(
                    GpuErrorKind::Readback,
                    "Decode GPU readback",
                    error.to_string(),
                )
            })?;
            Ok(values.to_vec())
        })
        .await
    }
}

/// A pooled storage buffer for shader results that the CPU reads back; clones share the buffer.
///
/// On unified memory the CPU maps the storage buffer itself; otherwise results are
/// copied into a staging buffer, which is mapped instead.
#[derive(Clone)]
pub struct ReadbackBuffer<'a>(Arc<PooledBuffer<'a>>);

impl Deref for ReadbackBuffer<'_> {
    type Target = wgpu::Buffer;

    /// Expose the storage buffer for binding to shaders.
    fn deref(&self) -> &wgpu::Buffer {
        &self.0
    }
}

/// Submitted commands whose outputs the CPU reads once they complete.
pub(crate) struct PendingReadback<'a> {
    submission: wgpu::SubmissionIndex,
    results: ReadbackResults<'a>,
}

/// The buffers that the CPU maps to read submitted outputs.
enum ReadbackResults<'a> {
    /// Unified memory: the output buffers themselves.
    Mapped(Vec<ReadbackBuffer<'a>>),
    /// A discrete GPU: one staging buffer per output, holding its copy.
    Staged(Vec<PooledBuffer<'a>>),
}

/// Copy `contents` to the start of a write-only mapping and zero the remainder.
fn write_zero_padded(target: WriteOnly<'_, [u8]>, contents: &[u8]) -> Result<()> {
    let (mut head, mut tail) = target
        .split_at_checked(contents.len())
        .map_err(|_| anyhow!("GPU upload exceeds the buffer size"))?;
    head.copy_from_slice(contents);
    tail.fill(0);
    Ok(())
}

// Unmapping also cancels a pending mapping. This synchronous cleanup is required if
// readback is cancelled or fails, and runs after every mapped view has been dropped.
struct UnmapOnDrop<'a> {
    device: &'a wgpu::Device,
    buffer: &'a wgpu::Buffer,
}
impl Drop for UnmapOnDrop<'_> {
    /// Unmap the readback buffer while suppressing secondary cleanup validation errors.
    fn drop(&mut self) {
        // A failed mapping is already idle, and unmap then produces a secondary
        // validation error. Cancellation races with that completion, so cleanup
        // captures and discards this secondary error; readback reports the cause.
        let cleanup = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        self.buffer.unmap();
        drop(cleanup);
    }
}

pub mod float_filters;
pub mod segmentation;
