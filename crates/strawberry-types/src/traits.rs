use std::{collections::HashMap, sync::Arc};

use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use image::RgbaImage;
use serde_value::Value;

use super::{
    AnnotationRecords, BackendToolType, CacheSlot, ChannelSet, FrontendMessage, ImageCollection,
    InputGeometry, PersistedState, PipelineData, PipelineObjectMessage, PlaneProgress, Position,
    Shape, StageOutput, ToolId, ToolInput, ToolState, overlay::ToolOverlay,
};

/// Named files stored alongside a tool's configuration in a pipeline archive.
pub type ToolAssets = HashMap<String, Vec<u8>>;

/// Publish an active stage's plane counts from the thread processing them.
pub type ReportPlaneProgress = Box<dyn FnMut(PlaneProgress) + Send>;

/// Adapts iterators so a processing loop reports its progress in planes.
pub trait PlaneProgressExt: ExactSizeIterator + Sized {
    /// Report one completed plane per iteration.
    fn report_progress(self, report_planes: ReportPlaneProgress) -> PlaneProgressIter<Self> {
        PlaneProgressIter {
            total: self.len(),
            completed: 0,
            items: self,
            report_planes,
        }
    }
}

impl<I: ExactSizeIterator> PlaneProgressExt for I {}

/// Iterator that counts an item's plane as finished when the loop asks for the next item.
pub struct PlaneProgressIter<I> {
    items: I,
    completed: usize,
    total: usize,
    report_planes: ReportPlaneProgress,
}

impl<I: Iterator> Iterator for PlaneProgressIter<I> {
    type Item = I::Item;

    /// Report the planes finished so far, then yield the next item.
    fn next(&mut self) -> Option<I::Item> {
        (self.report_planes)(PlaneProgress {
            completed: self.completed,
            total: self.total,
        });
        let item = self.items.next()?;
        self.completed = self.completed.saturating_add(1);
        Some(item)
    }
}

/// Stores the results of a multi-plane operation into planes in order, reporting each stored
/// plane as finished.
pub struct PlaneResults<I> {
    planes: I,
    completed: usize,
    total: usize,
    report_planes: ReportPlaneProgress,
}

impl<'a, I: ExactSizeIterator<Item = &'a mut Arc<RgbaImage>>> PlaneResults<I> {
    /// Prepare to replace `planes` in order, reporting that none is finished yet.
    pub fn new(planes: I, mut report_planes: ReportPlaneProgress) -> Self {
        let total = planes.len();
        report_planes(PlaneProgress {
            completed: 0,
            total,
        });
        Self {
            planes,
            completed: 0,
            total,
            report_planes,
        }
    }

    /// Replace the next plane with `image` and report it finished; `finish` rejects extra results.
    pub fn store(&mut self, image: RgbaImage) {
        self.completed = self.completed.saturating_add(1);
        if let Some(plane) = self.planes.next() {
            *plane = Arc::new(image);
            (self.report_planes)(PlaneProgress {
                completed: self.completed,
                total: self.total,
            });
        }
    }

    /// Check that the operation delivered exactly one result per plane.
    ///
    /// # Errors
    /// Returns an error if a plane received no result or results outnumbered planes.
    pub fn finish(self) -> anyhow::Result<()> {
        ensure!(
            self.completed == self.total,
            "Expected {} plane results but received {}",
            self.total,
            self.completed
        );
        Ok(())
    }
}

/// Trait for image processing tools (backend)
#[async_trait]
pub trait ToolBackend: Send + Sync {
    /// Process the images of the collection and return the stage's cacheable output. Stages that
    /// work plane by plane report one completed plane per output plane. For tools that take a
    /// channel selection, the collection may hold only the selected channels. Derived annotations
    /// on `StageOutput` are only retained for `WholeInput` and `ChannelCaching::Together` tools.
    ///
    /// # Errors
    /// Returns an error if processing fails.
    async fn process(
        &mut self,
        images: ImageCollection,
        report_planes: ReportPlaneProgress,
    ) -> Result<StageOutput>;

    /// Contribute or transform annotation layers after resolving this stage's image work.
    fn process_annotations(
        &self,
        _data: &mut PipelineData,
        _id: ToolId,
        _input: InputGeometry,
        _derived: Option<Arc<AnnotationRecords>>,
    ) {
    }

    /// Check if this tool is currently enabled
    fn is_enabled(&self) -> bool;

    /// Return whether this tool is accepting training labels on the canvas.
    fn is_labeling(&self) -> bool {
        false
    }

    /// Handle a tool message or canvas interaction.
    ///
    /// # Errors
    /// Returns an error if the input cannot be applied.
    fn handle_input(&mut self, input: ToolInput) -> Result<()>;

    /// Handle a tool message through the tool's input handler.
    ///
    /// # Errors
    /// Returns an error if the input handler cannot apply the message.
    fn handle_message(&mut self, message: PipelineObjectMessage) -> Result<()> {
        self.handle_input(ToolInput::Message(message))
    }

    /// Collect results from background work.
    ///
    /// # Errors
    /// Returns an error if background work fails or its results cannot be applied.
    fn poll_background(&mut self) -> Result<()> {
        Ok(())
    }
    /// Cancel any active canvas interaction owned by this tool.
    fn cancel_interaction(&mut self) {}
    /// Direct canvas edits and per-position annotations to the given position.
    fn select_position(&mut self, _position: Position) {}
    /// Return whether the tool is computing an overlay in the background, which the viewer shows
    /// as pipeline activity.
    fn has_pending_overlay(&self) -> bool {
        false
    }
    /// Report and consume pending overlay changes; return false by default.
    fn take_overlay_changes(&mut self) -> bool {
        false
    }
    /// Drain transient events queued by this tool.
    fn drain_events(&mut self) -> Vec<FrontendMessage>;

    /// Reconcile backend mutations against last known pipeline run; returns whether the pipeline needs processing.
    fn reconcile_state(&mut self) -> bool;

    /// Acknowledge state produced by latest processing run, without scheduling another pass.
    fn acknowledge_processed_state(&mut self);

    /// Enable or disable this tool
    fn set_enabled(&mut self, enabled: bool);

    /// Get the current state of the tool for synchronization
    fn get_state(&self) -> ToolState;

    /// Identify
    fn iam(&self) -> BackendToolType;

    /// Load parsed settings into a detached candidate.
    /// # Errors
    /// Returns an error if the wrapper is malformed or fields cannot be deserialized.
    fn load_persisted_state(
        &mut self,
        loaded_state: Value,
        assets: &ToolAssets,
        cli: bool,
    ) -> Result<()> {
        let Value::Map(variants) = loaded_state else {
            bail!("Expected an externally tagged tool state");
        };
        ensure!(variants.len() == 1, "Expected one tool state variant");
        let kind = self.iam();
        let Some((Value::String(tag), fields)) = variants.into_iter().next() else {
            bail!("Expected an externally tagged tool state");
        };
        ensure!(
            BackendToolType::from_state_tag(&tag).as_ref() == Some(&kind),
            "Unexpected persisted state for {}",
            kind.get_label()
        );
        self.load_fields(fields, assets, cli)
    }

    /// Load concrete settings and embedded files into a detached candidate.
    /// # Errors
    /// Returns an error if settings or assets cannot be loaded.
    fn load_fields(&mut self, fields: Value, _assets: &ToolAssets, _cli: bool) -> Result<()> {
        let Some(current) = self.persisted_state_mut() else {
            return Ok(());
        };
        current.load_persisted_fields(fields)
    }

    /// Serialize files that must travel with this tool's saved pipeline settings.
    /// # Errors
    /// Returns an error if an asset cannot be serialized.
    fn pipeline_assets(&self) -> Result<ToolAssets> {
        Ok(ToolAssets::new())
    }

    /// Expose the concrete state for loading, or `None` if loading is unsupported.
    fn persisted_state_mut(&mut self) -> Option<&mut dyn PersistedState> {
        None
    }

    /// Return the output cached in `slot` for the supplied input and current processing settings.
    fn valid_cached_output(
        &self,
        _slot: CacheSlot,
        _input: &ImageCollection,
    ) -> Option<StageOutput> {
        None
    }

    /// Refresh transient state when a processing pass restores this tool's output.
    fn refresh_after_cache_hit(&mut self) {}

    /// Cache the output of a successful run for the supplied input in `slot`.
    fn set_cached_output(
        &mut self,
        _slot: CacheSlot,
        _input: &ImageCollection,
        _output: StageOutput,
    ) {
    }

    /// Clear what a bypassed tool retains for `slot` if the upstream images keying it changed.
    fn reconcile_bypassed_input(&mut self, _slot: CacheSlot, _input: &ImageCollection) {}

    /// Keep only the cached results of these channels, discarding every other channel's entry.
    fn retain_cached_channels(&mut self, _channels: &ChannelSet) {}

    /// Invalidate reusable output while retaining input needed for canvas interactions.
    fn invalidate_cached_output(&mut self) {
        self.invalidate_cache();
    }

    /// Invalidate all processing caches, including cached input.
    fn invalidate_cache(&mut self) {}

    /// Discard state tied to the previous input images, which images of `shape` replace, as
    /// when a new collection is loaded.
    fn replace_input(&mut self, _shape: Shape) {}

    /// Describe user state that will be discarded if this tool's upstream image input changes,
    /// or `None` when recomputing on a new input discards nothing.
    fn get_input_change_impact(&self) -> Option<String> {
        None
    }

    /// Discard state tied to the previous upstream input after an input change is confirmed.
    /// The pipeline invalidates this tool's cache after calling this method.
    fn reset_for_input_change(&mut self) {}

    /// Return whether this stage modifies the images passed to downstream tools when active.
    fn modifies_downstream_images(&self) -> bool {
        true
    }

    /// Return whether applying `message` to this active stage would change the images passed
    /// to downstream tools.
    fn preview_message_affects_downstream_images(
        &mut self,
        _message: &PipelineObjectMessage,
    ) -> bool {
        self.modifies_downstream_images()
    }

    /// Get overlay elements to render on the primary viewer.
    /// Returns None if the tool doesn't produce overlays.
    fn get_overlays(&self, _id: ToolId) -> Option<ToolOverlay> {
        None
    }
}

/// Trait for frontend tool views (GPUI)
pub trait ToolFrontend {
    /// Initialize the tool view and connect its controls to the window.
    fn initialize(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>)
    where
        Self: Sized;
}
