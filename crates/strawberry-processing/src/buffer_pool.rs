//! Reuse of transient GPU buffers across tool invocations.
use std::{
    collections::VecDeque,
    ops::{Deref, DerefMut},
    sync::{Mutex, MutexGuard, PoisonError},
};

const MAX_IDLE_PER_KEY: usize = 8;
const MAX_IDLE_BYTES: u64 = 256 * 1024 * 1024;

/// Identifies interchangeable buffers: those with the same size and usage flags.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BufferKey {
    pub size: u64,
    pub usage: wgpu::BufferUsages,
}

impl BufferKey {
    /// Return the key under which this buffer can be reused.
    fn get_for(buffer: &wgpu::Buffer) -> Self {
        Self {
            size: buffer.size(),
            usage: buffer.usage(),
        }
    }
}

/// Idle GPU buffers awaiting reuse, and the command encoders that may still use them.
#[derive(Default)]
pub struct BufferPool {
    state: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    /// Least recently returned first.
    idle: VecDeque<IdleBuffer>,
    /// Total size of the idle buffers.
    idle_bytes: u64,
    /// Identifiers of open encoders in ascending order.
    open_encoders: Vec<u64>,
    /// The identifier the next opened encoder receives.
    next_encoder_id: u64,
}

struct IdleBuffer {
    /// The returned buffer.
    buffer: wgpu::Buffer,
    /// The newest encoder open when the buffer was returned. An upload into a reused buffer
    /// runs before every command not yet submitted, and this encoder, or an older one, may
    /// still record commands that read the previous contents, so the buffer waits until those
    /// encoders close.
    newest_open_encoder: Option<u64>,
}

impl BufferPool {
    /// Lock the pool state; it stays consistent if a holder panicked, so poisoning is ignored.
    fn lock_state(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the most recently returned reusable buffer with this key, if there is one.
    pub fn take_idle(&self, key: BufferKey) -> Option<PooledBuffer<'_>> {
        let buffer = self.lock_state().remove_idle(key)?;
        Some(self.lend(buffer))
    }

    /// Wrap a newly allocated buffer so that it returns to this pool when dropped.
    pub const fn lend(&self, buffer: wgpu::Buffer) -> PooledBuffer<'_> {
        PooledBuffer { buffer, pool: self }
    }

    /// Track a new command encoder until its commands are submitted or discarded.
    pub fn track_encoder(&self, encoder: wgpu::CommandEncoder) -> TrackedEncoder<'_> {
        let id = self.lock_state().open_encoder();
        TrackedEncoder {
            encoder,
            open: OpenEncoder { id, pool: self },
        }
    }
}

impl PoolState {
    /// Check that no encoder open when this buffer was returned is still open.
    fn is_reusable(&self, idle: &IdleBuffer) -> bool {
        idle.newest_open_encoder.is_none_or(|newest| {
            self.open_encoders
                .first()
                .is_none_or(|&oldest| oldest > newest)
        })
    }

    /// Remove the most recently returned reusable buffer with this key.
    fn remove_idle(&mut self, key: BufferKey) -> Option<wgpu::Buffer> {
        let index = self
            .idle
            .iter()
            .rposition(|idle| BufferKey::get_for(&idle.buffer) == key && self.is_reusable(idle))?;
        let idle = self.idle.remove(index)?;
        self.idle_bytes = self.idle_bytes.saturating_sub(key.size);
        Some(idle.buffer)
    }

    /// Add a buffer, dropping it or the least recently returned buffers to stay within limits.
    fn insert_idle(&mut self, buffer: wgpu::Buffer) {
        let key = BufferKey::get_for(&buffer);
        let same_key = self
            .idle
            .iter()
            .filter(|idle| BufferKey::get_for(&idle.buffer) == key)
            .count();
        if key.size > MAX_IDLE_BYTES || same_key >= MAX_IDLE_PER_KEY {
            return;
        }
        self.idle_bytes = self.idle_bytes.saturating_add(key.size);
        self.idle.push_back(IdleBuffer {
            buffer,
            newest_open_encoder: self.open_encoders.last().copied(),
        });
        while self.idle_bytes > MAX_IDLE_BYTES
            && let Some(oldest) = self.idle.pop_front()
        {
            self.idle_bytes = self.idle_bytes.saturating_sub(oldest.buffer.size());
        }
    }

    /// Record a newly opened encoder and return its identifier.
    fn open_encoder(&mut self) -> u64 {
        let id = self.next_encoder_id;
        self.next_encoder_id = id.saturating_add(1);
        self.open_encoders.push(id);
        id
    }

    /// Forget a submitted or discarded encoder.
    fn close_encoder(&mut self, id: u64) {
        self.open_encoders.retain(|&open| open != id);
    }
}

/// A buffer lent by the pool; dropping it returns the buffer for reuse.
///
/// Keep the handle until the commands that use the buffer are recorded in an encoder from
/// `GpuImageProcessor::create_command_encoder`: the pool holds a buffer returned while such an
/// encoder is open until it closes. Buffers are only mapped through borrows that unmap before
/// returning, so a handle never returns a mapped buffer to the pool.
pub struct PooledBuffer<'a> {
    buffer: wgpu::Buffer,
    pool: &'a BufferPool,
}

impl Deref for PooledBuffer<'_> {
    type Target = wgpu::Buffer;

    /// Expose the pooled buffer for binding, copying, and mapping.
    fn deref(&self) -> &wgpu::Buffer {
        &self.buffer
    }
}

impl Drop for PooledBuffer<'_> {
    /// Return the buffer to its pool for the next request with the same size and usage.
    fn drop(&mut self) {
        // Submitted work may still use the buffer. Reuse is safe because later
        // uploads and dispatches execute after it in queue order, and mapping waits
        // for it to finish.
        self.pool.lock_state().insert_idle(self.buffer.clone());
    }
}

/// A command encoder registered with the buffer pool while it is open.
pub struct TrackedEncoder<'a> {
    encoder: wgpu::CommandEncoder,
    open: OpenEncoder<'a>,
}

impl TrackedEncoder<'_> {
    /// Submit the recorded commands, then release buffers held back for this encoder.
    pub fn submit(self, queue: &wgpu::Queue) -> wgpu::SubmissionIndex {
        let Self { encoder, open } = self;
        let submission = queue.submit([encoder.finish()]);
        drop(open);
        submission
    }
}

impl Deref for TrackedEncoder<'_> {
    type Target = wgpu::CommandEncoder;

    /// Expose the encoder for recording commands.
    fn deref(&self) -> &wgpu::CommandEncoder {
        &self.encoder
    }
}

impl DerefMut for TrackedEncoder<'_> {
    /// Expose the encoder for recording commands.
    fn deref_mut(&mut self) -> &mut wgpu::CommandEncoder {
        &mut self.encoder
    }
}

/// Closes its encoder in the pool when dropped, after submission or on discard.
struct OpenEncoder<'a> {
    id: u64,
    pool: &'a BufferPool,
}

impl Drop for OpenEncoder<'_> {
    /// Mark the encoder closed so buffers returned while it was open become reusable.
    fn drop(&mut self) {
        self.pool.lock_state().close_encoder(self.id);
    }
}
