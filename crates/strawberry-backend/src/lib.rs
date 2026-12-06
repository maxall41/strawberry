// wgpu auto-trait checks exceed the default compiler recursion depth.
#![recursion_limit = "256"]

use std::{
    iter, mem,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use image::{ImageReader, RgbaImage};
use num_traits::ToPrimitive;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use anyhow::{Context as _, Error, Result, anyhow, ensure};
use strawberry_processing::{
    GpuImageProcessor, colorspace::GpuColorspaceConverter, compositor::GpuCompositor,
};

// Import all types from strawberry-types
use strawberry_types::{
    AnnotationCommand, AnnotationLayerTarget, AnnotationLoadConfirmation, BackendToolType,
    CanvasTarget, CommandResult, CommandSender, Coordinates, Dimension, ExportScope,
    FrontendMessage, ImageArrangement, ImageCollection, InputChangeConfirmation,
    ManualAnnotationTool, OutputFrame, PendingProcessing, PipelineCommand, PipelineData,
    PipelineObjectMessage, PipelineProgress, ToolId, ToolInput, ToolState,
    describe_lost_channels, overlay,
};

use annotations::{AnnotationContext, AnnotationEditor, ImagePoint};
use canvas::{GestureOwner, resolve_canvas_owner};
use stage::{CacheLookup, PassProgress, ProcessingPass};
use tools::{
    ToolManager,
    manager::{AffectedTool, GuardedMutation, PendingInputChange, ToolInstance},
};
use utils::file_io::ImageArchiveWriter;

mod annotations;
mod canvas;
pub mod hyperstack;
mod segmentation;
mod stage;
pub mod tools;
mod utils;

/// Pipeline that processes images through a series of tools
pub struct Pipeline {
    /// Tools in the pipeline, processed in order
    tool_manager: ToolManager,
    /// Channel for receiving commands
    command_receiver: mpsc::UnboundedReceiver<PipelineCommand>,
    /// Channel for sending output results
    output_sender: broadcast::Sender<FrontendMessage>,
    /// Latest-only channel for output frames, so the broadcast ring never pins full-resolution images
    output_frame_sender: watch::Sender<Option<OutputFrame>>,
    /// Bumped per Load command; published with each frame so consumers can match results to the load that produced them
    load_generation: u64,
    /// Input images to process
    input_images: ImageCollection,
    /// Captured owner of the current canvas gesture
    gesture_owner: Option<GestureOwner>,
    /// Manual annotation layers and interaction state for this image load.
    annotation_editor: AnnotationEditor,
    /// Whether overlays are currently dirty and need to be resent to the client.
    overlays_dirty: bool,
    /// Whether the frontend was told a tool is computing an overlay in the background.
    overlay_activity_shown: bool,
    /// Output of the last successful run
    last_output: PipelineData,
    /// Revision value of the latest pipeline output; used to disambiguate annotations between pipeline runs.
    process_revision: u64,
    /// Plane shown in the viewer; interactive tools edit its position
    view: Coordinates,
    /// The canvas may retain an older successful frame after a failed run.
    output_is_current: bool,
    /// Reference to GPU image processor
    gpu: Arc<GpuImageProcessor>,
    /// Colorspace conversions
    colorspace_converter: GpuColorspaceConverter,
    /// Composites the channels at the displayed position for `ExportScope::CompositeView`.
    fallback_compositor: GpuCompositor,
    /// Deferred edit waiting for user confirmation to reset downstream tools.
    pending_input_change: Option<PendingInputChange>,
    /// Publishes the active input-change confirmation request without broadcast lag loss.
    input_change_sender: watch::Sender<Option<InputChangeConfirmation>>,
    /// Monotonic identifier for pending input-change confirmation prompts.
    next_confirmation_id: u64,
}

impl Pipeline {
    /// Create a new pipeline with the given tools
    /// # Errors
    /// Returns an error if configuration, image processing, file I/O, or communication fails.
    pub async fn new() -> Result<(
        Self,
        CommandSender,
        broadcast::Receiver<FrontendMessage>,
        watch::Receiver<Option<OutputFrame>>,
    )> {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (output_tx, output_rx) = broadcast::channel(1000);
        let (frame_tx, frame_rx) = watch::channel(None);
        let (input_change_tx, _) = watch::channel(None);

        let gpu_image_processor = Arc::new(GpuImageProcessor::new().await?);

        let tool_manager = ToolManager::new(gpu_image_processor.clone());
        let pipeline = Self {
            tool_manager,
            command_receiver: command_rx,
            output_sender: output_tx,
            output_frame_sender: frame_tx,
            load_generation: 0,
            input_images: ImageCollection::default(),
            gesture_owner: None,
            annotation_editor: AnnotationEditor::default(),
            overlays_dirty: true,
            overlay_activity_shown: false,
            last_output: PipelineData::default(),
            process_revision: 0,
            view: Coordinates::default(),
            output_is_current: false,
            gpu: gpu_image_processor.clone(),
            fallback_compositor: GpuCompositor::new(gpu_image_processor.clone()).await?,
            colorspace_converter: GpuColorspaceConverter::new(gpu_image_processor).await?,
            pending_input_change: None,
            input_change_sender: input_change_tx,
            next_confirmation_id: 1,
        };

        Ok((pipeline, command_tx, output_rx, frame_rx))
    }

    /// Collect overlays from all tools
    fn collect_overlays(&self) -> overlay::OverlayCollection {
        let mut collection = overlay::OverlayCollection::new();
        for (id, tool) in &self.tool_manager.tools {
            if tool.is_enabled()
                && let Some(overlay) = tool.get_overlays(*id)
            {
                collection.merge(overlay);
            }
        }
        collection
    }

    /// Restore the valid upstream results, replaying annotation operations from the native grid.
    ///
    /// # Errors
    /// Returns an error when a stage rejects its input or produces invalid annotations.
    fn resume_from_cached_prefix(
        &mut self,
        start_index: usize,
        pass: &mut ProcessingPass,
    ) -> Result<usize> {
        let policy = self.tool_manager.channel_loss;
        let labels = self.tool_manager.get_tool_labels();
        for (index, ((&id, tool), label)) in self
            .tool_manager
            .tools
            .iter_mut()
            .zip(&labels)
            .take(start_index)
            .enumerate()
        {
            let work = tool
                .prepare_stage_input(&pass.data.images, policy)
                .with_context(|| label.clone())?;
            let output = match work {
                None => None,
                Some(work) => match tool
                    .look_up_cached_stage(work, &pass.data.images)
                    .with_context(|| label.clone())?
                {
                    CacheLookup::Hit(output) => Some(output),
                    CacheLookup::Miss { .. } => return Ok(index),
                },
            };
            pass.finish_stage(id, tool, output)
                .with_context(|| label.clone())?;
        }
        Ok(start_index)
    }

    /// Process the ordered stages and publish their image and annotation results together.
    ///
    /// # Errors
    /// Returns an error if a stage fails or its output cannot be published.
    async fn process_from(&mut self, start_index: usize) -> Result<()> {
        self.output_is_current = false;
        let start_time = Instant::now();
        ensure!(!self.input_images.is_empty(), "No input images provided");

        let mut pass = ProcessingPass::new(self.input_images.clone());
        let earliest = self.resume_from_cached_prefix(start_index, &mut pass)?;
        let total = self
            .tool_manager
            .tools
            .values()
            .skip(earliest)
            .filter(|tool| tool.is_active_stage())
            .count();
        let mut progress = PassProgress::new(self.output_sender.clone(), total);
        let policy = self.tool_manager.channel_loss;
        let labels = self.tool_manager.get_tool_labels();
        let mut next_stage = 0_usize;
        for ((&id, tool), label) in self
            .tool_manager
            .tools
            .iter_mut()
            .zip(&labels)
            .skip(earliest)
        {
            let counted = tool.is_active_stage();
            let work = tool
                .prepare_stage_input(&pass.data.images, policy)
                .with_context(|| label.clone())?;
            let output = if let Some(work) = work {
                let stage = next_stage;
                next_stage = next_stage.saturating_add(1);
                Some(
                    match tool
                        .look_up_cached_stage(work, &pass.data.images)
                        .with_context(|| label.clone())?
                    {
                        CacheLookup::Hit(output) => {
                            tool.refresh_after_cache_hit();
                            output
                        }
                        CacheLookup::Miss { merge_target, work } => {
                            let report = progress.start_stage(stage, label);
                            tool.process_missed_stage(work, merge_target, report, &self.gpu)
                                .await
                                .with_context(|| label.clone())?
                        }
                    },
                )
            } else {
                if counted {
                    progress.uncount_bypassed_stage();
                }
                None
            };
            pass.finish_stage(id, tool, output)
                .with_context(|| label.clone())?;
        }

        self.ensure_no_stage_gpu_errors("Publish pipeline output")?;
        self.commit_pass(pass)?;
        println!("Pipeline processing took: {:.2?}", start_time.elapsed());
        Ok(())
    }

    /// Publish the images and generated annotations of one successful pass.
    fn commit_pass(&mut self, pass: ProcessingPass) -> Result<()> {
        let revision = self
            .process_revision
            .checked_add(1)
            .context("Output revision exhausted")?;
        self.cancel_canvas_input();
        if self.last_output.grid != pass.data.grid {
            self.annotation_editor.clear_mode();
        }
        self.tool_manager
            .apply_stage_input_geometries(&pass.stage_geometries);
        self.last_output = pass.data;
        self.process_revision = revision;
        self.clamp_view();
        self.output_is_current = true;
        self.publish_output_frame()
    }

    /// Keep the view inside the output bounds after tools change its shape, moving tool edits with it.
    fn clamp_view(&mut self) {
        let shape = self.last_output.images.get_shape();
        let mut view = self.view;
        for dimension in Dimension::ALL {
            let last = shape.get_extent(dimension).saturating_sub(1);
            view.set(dimension, view.get(dimension).min(last));
        }
        self.set_view(view);
    }

    /// Show the plane at `coordinates`; moving to another position directs per-position tool
    /// edits there and ends gestures begun on the previous position.
    fn set_view(&mut self, coordinates: Coordinates) {
        if coordinates != self.view {
            self.cancel_canvas_input();
        }
        if coordinates.position() != self.view.position() {
            self.tool_manager.select_position(coordinates.position());
        }
        self.view = coordinates;
    }

    /// Return the viewed output plane.
    fn get_displayed_image(&self) -> Result<Arc<RgbaImage>> {
        self.last_output
            .images
            .get_plane(self.view)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "No output image available for {}",
                    self.view.describe(self.last_output.images.get_shape())
                )
            })
    }

    /// Publish the displayed image to the viewer.
    fn publish_output_frame(&self) -> Result<()> {
        let context = self.build_annotation_context();
        self.output_frame_sender.send_replace(Some(OutputFrame {
            load_generation: self.load_generation,
            coordinates: self.view,
            geometry: self.last_output.get_geometry(),
            image: self.get_displayed_image()?,
            process_revision: self.process_revision,
            annotation_input_revision: self.annotation_editor.get_input_revision(),
            annotations: Arc::new(self.annotation_editor.build_snapshot(&context)),
            segmentation_labeling: self.get_labeling_tool().is_some(),
            is_current: self.output_is_current,
        }));
        Ok(())
    }

    /// Flag the displayed frame as out of date after a failed run, if it is, keeping its image on screen.
    fn flag_stale_output_frame(&self) {
        if self.output_is_current {
            return;
        }
        self.output_frame_sender
            .send_if_modified(|frame| match frame {
                Some(frame) if frame.is_current => {
                    frame.is_current = false;
                    true
                }
                _ => false,
            });
    }

    /// Composite the channels at the displayed position into one image.
    async fn composite_displayed_position(&self) -> Result<Arc<RgbaImage>> {
        let channels: Vec<_> = self
            .last_output
            .images
            .channels_at(self.view.position())
            .cloned()
            .collect();
        match channels.as_slice() {
            [image] => Ok(image.clone()),
            _ => Ok(Arc::new(
                self.fallback_compositor.composite_images(&channels).await?,
            )),
        }
    }

    /// Convert an output plane from BGRA to RGBA, rejecting GPU failures during conversion.
    async fn convert_output_plane(&mut self, image: &RgbaImage) -> Result<RgbaImage> {
        let converted = self
            .colorspace_converter
            .convert_bgra_to_rgba(image)
            .await?;
        self.ensure_no_stage_gpu_errors("Write pipeline output")?;
        Ok(converted)
    }

    /// Return every output plane, named by its coordinates for export.
    fn get_named_views(&self) -> Vec<(String, Arc<RgbaImage>)> {
        let shape = self.last_output.images.get_shape();
        shape
            .coordinates()
            .filter_map(|coordinates| {
                let name = coordinates
                    .get_spanned_indices(shape)
                    .map(|(dimension, number)| {
                        let width = shape.get_extent(dimension).to_string().len();
                        format!("{}{number:0width$}", dimension.get_label().to_lowercase())
                    })
                    .collect::<Vec<_>>()
                    .join("_");
                self.last_output
                    .images
                    .get_plane(coordinates)
                    .map(|image| (name, image.clone()))
            })
            .collect()
    }

    /// Convert from internal BGRA representation to external file format and write, per `ExportScope` reqs.
    async fn save_output(&mut self, file: &Path, scope: ExportScope) -> Result<()> {
        ensure!(
            self.output_is_current,
            "No current pipeline output to save; process the image successfully first"
        );
        self.ensure_no_stage_gpu_errors("Save pipeline output")?;
        let image = match scope {
            ExportScope::CurrentView => self.get_displayed_image()?,
            ExportScope::CompositeView => self.composite_displayed_position().await?,
            ExportScope::AllViews => {
                // Converting and appending one plane at a time holds one RGBA plane, not the stack.
                let mut archive = ImageArchiveWriter::create(file)?;
                for (name, plane) in self.get_named_views() {
                    archive.append(&name, &self.convert_output_plane(&plane).await?)?;
                }
                return archive.finish();
            }
        };
        self.convert_output_plane(&image).await?.save(file)?;
        Ok(())
    }

    /// Apply queued commands, reconcile tool state, and process pending image changes.
    ///
    /// # Errors
    /// Command failures are reported to their reply channels and frontend feedback;
    /// this method currently always returns `Ok(())`.
    pub async fn process_commands(&mut self) -> Result<()> {
        self.ensure_no_remaining_gpu_errors();
        let commands: Vec<_> = iter::from_fn(|| self.command_receiver.try_recv().ok()).collect();
        let mut pending_processing_from = PendingProcessing::default();
        for cmd in commands {
            let previous_labeling = self.get_labeling_tool();
            self.dispatch_command(cmd, &mut pending_processing_from)
                .await;
            let labeling = self.get_labeling_tool();
            if labeling != previous_labeling {
                self.cancel_canvas_input();
                if labeling.is_some() {
                    self.annotation_editor.clear_mode();
                }
                self.refresh_annotation_view();
            }
        }
        if let Err(error) = self.flush_processing(&mut pending_processing_from).await {
            self.report_error("Pipeline processing failed", &error);
        }
        self.ensure_no_remaining_gpu_errors();
        self.flag_stale_output_frame();
        Ok(())
    }

    /// Execute one queued pipeline command and record any pending processing barrier.
    async fn dispatch_command(
        &mut self,
        cmd: PipelineCommand,
        pending_processing_from: &mut PendingProcessing,
    ) {
        match cmd {
            PipelineCommand::Load {
                files,
                arrangement,
                confirmed_annotations,
                reply,
            } => self.handle_load_command(
                &files,
                &arrangement,
                confirmed_annotations,
                reply,
                pending_processing_from,
            ),
            PipelineCommand::AddTool { kind, reply } => {
                self.handle_add_tool(&kind, reply).await;
            }
            PipelineCommand::RemoveTool(id) => self.handle_guarded_mutation(
                GuardedMutation::RemoveTool(id),
                pending_processing_from,
            ),
            PipelineCommand::MoveTool { id, before } => self.handle_guarded_mutation(
                GuardedMutation::MoveTool { id, before },
                pending_processing_from,
            ),
            PipelineCommand::SelectTool(id) => self.tool_manager.select(id),
            PipelineCommand::ToggleToolChannel { id, channel } => self.handle_guarded_mutation(
                GuardedMutation::ToggleToolChannel { id, channel },
                pending_processing_from,
            ),
            PipelineCommand::DismissLostChannels(id) => {
                self.tool_manager.dismiss_lost_channels(id);
            }
            PipelineCommand::SetEnabled { id, enabled } => self.handle_guarded_mutation(
                GuardedMutation::SetEnabled { id, enabled },
                pending_processing_from,
            ),
            PipelineCommand::ToolMessage { id, message } => self.handle_guarded_mutation(
                GuardedMutation::ToolMessage { id, message },
                pending_processing_from,
            ),
            PipelineCommand::ResolveInputChange { id, confirmed } => {
                self.handle_resolve_input_change(id, confirmed, pending_processing_from);
            }
            PipelineCommand::SubscribeInputChange(reply) => {
                let _ = reply.send(self.input_change_sender.subscribe());
            }
            PipelineCommand::SubscribePipeline(reply) => {
                self.overlays_dirty |= self.tool_manager.publish();
                let _ = reply.send(self.tool_manager.subscribe_pipeline_state());
            }
            PipelineCommand::SubscribeTool { id, reply } => self.handle_subscribe_tool(id, reply),
            PipelineCommand::SavePipeline { path, reply } => self.handle_save_pipeline(&path, reply),
            PipelineCommand::LoadPipeline { path, cli, reply } => {
                self.handle_load_pipeline(&path, cli, reply, pending_processing_from)
                    .await;
            }
            PipelineCommand::SaveOutput { path, scope, reply } => {
                self.handle_save_output(&path, scope, reply, pending_processing_from)
                    .await;
            }
            PipelineCommand::Annotations {
                target,
                command,
                reply,
            } => {
                self.handle_annotations_command(target, command, reply, pending_processing_from)
                    .await;
            }
            PipelineCommand::SelectView {
                coordinates,
                load_generation,
            } => self.handle_select_view(coordinates, load_generation),
            PipelineCommand::RequestOverlays => self.publish_overlays(),
            PipelineCommand::InteractionStart(x, y, target) => {
                self.route_canvas_input(target, ToolInput::InteractionStart(x, y));
            }
            PipelineCommand::HandleClick(x, y, target) => {
                self.route_canvas_input(target, ToolInput::HandleClick(x, y));
            }
            PipelineCommand::InteractionMove(x, y, target) => {
                self.route_canvas_input(target, ToolInput::InteractionMove(x, y));
            }
            PipelineCommand::InteractionEnd(target) => {
                self.route_canvas_input(target, ToolInput::InteractionEnd);
            }
        }
    }

    /// Load a new image collection and schedule processing from the start of the stack.
    fn handle_load_command(
        &mut self,
        files: &[PathBuf],
        arrangement: &ImageArrangement,
        confirmed_annotations: Option<AnnotationLoadConfirmation>,
        reply: CommandResult,
        pending_processing_from: &mut PendingProcessing,
    ) {
        let result = self.load_images(files, arrangement, confirmed_annotations);
        if result.is_ok() {
            pending_processing_from.request_processing(0);
        } else {
            self.finish_pipeline_activity();
        }
        self.complete_operation(reply, result, "File operation failed", None);
    }

    /// Construct and attach a new tool instance, seeding it with the current input shape.
    async fn handle_add_tool(
        &mut self,
        kind: &BackendToolType,
        reply: oneshot::Sender<Result<ToolId, String>>,
    ) {
        let result = self
            .tool_manager
            .add_tool(kind, self.view.position())
            .await;
        match &result {
            Ok(id) => {
                if let Some(tool) = self.tool_manager.tools.get_mut(id)
                    && !self.input_images.is_empty()
                {
                    tool.replace_input(self.input_images.get_shape());
                }
            }
            Err(error) => self.report_error("Tool initialization failed", error),
        }
        let _ = reply.send(result.map_err(|error| format!("{error:#}")));
    }

    /// Clear any pending input-change confirmation and notify confirmation subscribers.
    fn clear_pending_input_change(&mut self) {
        self.pending_input_change = None;
        self.input_change_sender.send_replace(None);
    }

    /// Apply a guarded edit when no downstream tools are affected, or defer it for confirmation.
    fn handle_guarded_mutation(
        &mut self,
        mutation: GuardedMutation,
        pending_processing_from: &mut PendingProcessing,
    ) {
        if self.pending_input_change.is_some() {
            self.republish_cancelled_mutation(&mutation);
            return;
        }
        let affected = self.tool_manager.find_input_change_impacts(&mutation);
        if affected.is_empty() {
            self.apply_guarded_mutation(mutation, pending_processing_from);
            return;
        }
        self.request_input_change_confirmation(mutation, affected);
    }

    /// Store a deferred edit and publish a confirmation request listing every affected tool.
    fn request_input_change_confirmation(
        &mut self,
        mutation: GuardedMutation,
        affected: Vec<AffectedTool>,
    ) {
        if self.input_change_sender.receiver_count() == 0 {
            self.republish_cancelled_mutation(&mutation);
            return;
        }
        let id = self.next_confirmation_id;
        self.next_confirmation_id = self.next_confirmation_id.wrapping_add(1).max(1);
        let affected_ids = affected.iter().map(|tool| tool.id).collect();
        let notices = affected.into_iter().map(|tool| tool.notice).collect();
        self.pending_input_change = Some(PendingInputChange {
            id,
            mutation,
            affected_ids,
        });
        self.input_change_sender
            .send_replace(Some(InputChangeConfirmation {
                id,
                affected: notices,
            }));
    }

    /// Apply or cancel a deferred pipeline edit once the user answers its confirmation prompt.
    fn handle_resolve_input_change(
        &mut self,
        id: u64,
        confirmed: bool,
        pending_processing_from: &mut PendingProcessing,
    ) {
        let Some(pending) = self
            .pending_input_change
            .take_if(|pending| pending.id == id)
        else {
            return;
        };
        self.input_change_sender.send_replace(None);
        if !confirmed {
            self.republish_cancelled_mutation(&pending.mutation);
            return;
        }
        let current_affected = self
            .tool_manager
            .find_input_change_impacts(&pending.mutation);
        if current_affected
            .iter()
            .any(|tool| !pending.affected_ids.contains(&tool.id))
        {
            self.request_input_change_confirmation(pending.mutation, current_affected);
            return;
        }
        let applied = self.apply_guarded_mutation(pending.mutation, pending_processing_from);
        if applied && !current_affected.is_empty() {
            self.cancel_canvas_input();
            for affected in &current_affected {
                if let Some((index, _, tool)) = self.tool_manager.tools.get_full_mut(&affected.id) {
                    tool.reset_for_input_change();
                    tool.invalidate_cache();
                    if tool.is_enabled() {
                        pending_processing_from.request_processing(index);
                    }
                }
            }
            self.overlays_dirty = true;
        }
    }

    /// Execute a pipeline mutation after any required confirmation has been granted, returning
    /// whether the mutation succeeded.
    fn apply_guarded_mutation(
        &mut self,
        mutation: GuardedMutation,
        pending_processing_from: &mut PendingProcessing,
    ) -> bool {
        match mutation {
            GuardedMutation::RemoveTool(id) => {
                let existed = self.tool_manager.tools.contains_key(&id);
                self.tool_manager.remove_tool(id);
                existed
            }
            GuardedMutation::MoveTool { id, before } => {
                self.tool_manager.move_tool(id, before).is_some_and(|index| {
                    pending_processing_from.request_processing(index);
                    true
                })
            }
            GuardedMutation::ToggleToolChannel { id, channel } => {
                match self.tool_manager.toggle_channel(id, channel) {
                    Ok(Some(index)) => {
                        pending_processing_from.request_processing(index);
                        true
                    }
                    Ok(None) => false,
                    Err(error) => {
                        self.report_error("Channel selection failed", &error);
                        false
                    }
                }
            }
            GuardedMutation::SetEnabled { id, enabled } => self.handle_set_enabled(id, enabled),
            GuardedMutation::ToolMessage { id, message } => self.handle_tool_message(id, message),
        }
    }

    /// Re-emit the targeted tool's current state so cancelled controls revert visually.
    fn republish_cancelled_mutation(&self, mutation: &GuardedMutation) {
        if let Some(tool) = self.tool_manager.tools.get(&mutation.get_target_tool()) {
            tool.republish_state();
        }
    }

    /// Enable or disable a tool, transferring canvas focus when enabling a labeling stage.
    fn handle_set_enabled(&mut self, id: ToolId, enabled: bool) -> bool {
        let Some(tool) = self.tool_manager.tools.get_mut(&id) else {
            return false;
        };
        if tool.is_enabled() == enabled {
            return false;
        }
        tool.set_enabled(enabled);
        if !enabled {
            tool.cancel_interaction();
            if self.gesture_owner == Some(GestureOwner::Tool(id)) {
                self.gesture_owner = None;
            }
        } else if tool.is_labeling() {
            self.tool_manager.select(Some(id));
        }
        true
    }

    /// Deliver one tool message and select the tool if it enters labeling mode.
    fn handle_tool_message(&mut self, id: ToolId, message: PipelineObjectMessage) -> bool {
        let Some(tool) = self.tool_manager.tools.get_mut(&id) else {
            return false;
        };
        let was_labeling = tool.is_labeling();
        match tool.handle_message(message) {
            Ok(()) => {
                if !was_labeling && tool.is_labeling() {
                    self.tool_manager.select(Some(id));
                }
                true
            }
            Err(error) => {
                self.report_error("Tool command failed", &error);
                false
            }
        }
    }

    /// Publish pending state and return a subscription to one tool instance's settings.
    fn handle_subscribe_tool(
        &mut self,
        id: ToolId,
        reply: oneshot::Sender<Option<watch::Receiver<ToolState>>>,
    ) {
        self.overlays_dirty |= self.tool_manager.publish();
        let _ = reply.send(
            self.tool_manager
                .tools
                .get(&id)
                .map(ToolInstance::subscribe_state),
        );
    }

    /// Save the live pipeline stack to disk and report the result.
    fn handle_save_pipeline(&self, path: &Path, reply: CommandResult) {
        let result = self.tool_manager.save_pipeline(path);
        self.complete_operation(
            reply,
            result,
            "File operation failed",
            Some("Pipeline saved"),
        );
    }

    /// Replace the live pipeline stack from a saved archive and schedule reprocessing.
    async fn handle_load_pipeline(
        &mut self,
        path: &Path,
        cli: bool,
        reply: CommandResult,
        pending_processing_from: &mut PendingProcessing,
    ) {
        let result = self
            .tool_manager
            .load_pipeline(path, cli, self.view.position())
            .await;
        if result.is_ok() {
            self.clear_pending_input_change();
            self.cancel_canvas_input();
            for tool in self.tool_manager.tools.values_mut() {
                if !self.input_images.is_empty() {
                    tool.replace_input(self.input_images.get_shape());
                }
            }
            pending_processing_from.request_processing(0);
        }
        self.complete_operation(
            reply,
            result,
            "File operation failed",
            Some("Pipeline loaded"),
        );
    }

    /// Flush pending processing before writing the requested output scope to disk.
    async fn handle_save_output(
        &mut self,
        path: &Path,
        scope: ExportScope,
        reply: CommandResult,
        pending_processing_from: &mut PendingProcessing,
    ) {
        let result = match self.flush_processing(pending_processing_from).await {
            Ok(()) => self.save_output(path, scope).await,
            Err(error) => Err(error),
        };
        // Save replies already produce GUI feedback, unlike background processing.
        if let Err(error) = &result {
            eprintln!("Image save failed: {error:#}");
        }
        let _ = reply.send(result.map_err(|e| format!("{e:#}")));
    }

    /// Apply an annotation command and report its completion or error feedback.
    async fn handle_annotations_command(
        &mut self,
        target: CanvasTarget,
        command: AnnotationCommand,
        reply: CommandResult,
        pending_processing_from: &mut PendingProcessing,
    ) {
        let success = command.get_success_message();
        let result = self
            .apply_annotation_command(target, command, pending_processing_from)
            .await;
        self.complete_operation(reply, result, "Annotation action failed", success);
    }

    /// Switch the viewed plane when the request matches the current image load.
    fn handle_select_view(&mut self, coordinates: Coordinates, load_generation: u64) {
        if load_generation == self.load_generation
            && let Err(error) = self.select_view(coordinates)
        {
            self.report_error("Image selection failed", &error);
        }
    }

    /// Report a command result as user feedback and send its reply.
    fn complete_operation(
        &self,
        reply: CommandResult,
        result: Result<()>,
        error_context: &str,
        success: Option<&str>,
    ) {
        match &result {
            Ok(()) => {
                if let Some(text) = success {
                    let _ = self.output_sender.send(FrontendMessage::success(text));
                }
            }
            Err(error) => self.report_error(error_context, error),
        }
        let _ = reply.send(result.map_err(|error| format!("{error:#}")));
    }

    /// Load images as BGRA planes in the requested arrangement, invalidating previous processing
    /// and clearing the displayed frame.
    fn load_images(
        &mut self,
        files: &[PathBuf],
        arrangement: &ImageArrangement,
        confirmed_annotations: Option<AnnotationLoadConfirmation>,
    ) -> Result<()> {
        if let Some(confirmation) = self
            .annotation_editor
            .get_load_confirmation(self.load_generation)
        {
            ensure!(
                confirmed_annotations == Some(confirmation),
                "Confirm discarding the current annotations before opening a new image"
            );
        }
        ensure!(!files.is_empty(), "No input images provided");
        let _ = self
            .output_sender
            .send(FrontendMessage::PipelineProgress(PipelineProgress {
                stage: 0,
                total: 1,
                name: "Loading images".into(),
                planes: None,
            }));
        let mut images = Vec::with_capacity(files.len());
        for file in files {
            let mut image = ImageReader::open(file)
                .with_context(|| format!("Failed to open {}", file.display()))?
                .decode()
                .with_context(|| format!("Failed to decode {}", file.display()))?
                .into_rgba8();
            for pixel in image.pixels_mut() {
                pixel.0.swap(0, 2);
            }
            images.push(Arc::new(image));
        }
        let images = ImageCollection::arrange(images, arrangement)?;
        let generation = self
            .load_generation
            .checked_add(1)
            .ok_or_else(|| anyhow!("Load generation exhausted"))?;
        for tool in self.tool_manager.tools.values_mut() {
            tool.cancel_interaction();
            tool.invalidate_cache();
            tool.replace_input(images.get_shape());
            tool.reset_input_channel_count();
        }
        self.clear_pending_input_change();
        self.gesture_owner = None;
        self.annotation_editor = AnnotationEditor::default();
        self.tool_manager.clear_stage_input_geometries();
        self.set_view(Coordinates::default());
        self.last_output = PipelineData::default();
        self.input_images = images;
        self.load_generation = generation;
        self.output_is_current = false;
        // The previous load's frame no longer matches the output, so viewers must stop
        // offering its images for selection.
        self.output_frame_sender.send_replace(None);
        Ok(())
    }

    /// Show another plane and direct per-position tool edits to its position. After a failed
    /// run the plane comes from the last successful output, so edits stay on the plane shown.
    fn select_view(&mut self, coordinates: Coordinates) -> Result<()> {
        let shape = self.last_output.images.get_shape();
        ensure!(
            shape.contains(coordinates),
            "Image {} is not loaded",
            coordinates.describe(shape)
        );
        self.set_view(coordinates);
        self.publish_output_frame()
    }

    /// Identify the image and plane currently offered for canvas interaction.
    const fn get_canvas_target(&self) -> CanvasTarget {
        CanvasTarget {
            load_generation: self.load_generation,
            grid: self.last_output.grid,
            coordinates: self.view,
            process_revision: self.process_revision,
            annotation_input_revision: self.annotation_editor.get_input_revision(),
        }
    }

    /// Identify the selected segmentation stage when training owns the canvas.
    fn get_labeling_tool(&self) -> Option<ToolId> {
        self.tool_manager.selected_tool.filter(|id| {
            self.tool_manager
                .tools
                .get(id)
                .is_some_and(|tool| tool.is_labeling())
        })
    }

    /// Release any active gesture owner and cancel an owned labeling tool's stroke.
    fn release_gesture_owner(&mut self) {
        if let Some(GestureOwner::Tool(id)) = self.gesture_owner.take()
            && let Some(tool) = self.tool_manager.tools.get_mut(&id)
        {
            tool.cancel_interaction();
        }
    }

    /// Cancel active gestures and drop any unpaired tracing click.
    fn cancel_canvas_input(&mut self) {
        self.release_gesture_owner();
        self.annotation_editor.cancel_input();
    }

    /// Look up the same instance names used in the Pipeline tab.
    fn get_annotation_labels(&self) -> Vec<(ToolId, String)> {
        self.tool_manager
            .tools
            .keys()
            .copied()
            .zip(self.tool_manager.get_tool_labels())
            .collect()
    }

    /// Build a snapshot of the displayed image context for annotation commands and overlays.
    fn build_annotation_context(&self) -> AnnotationContext {
        AnnotationContext {
            target: self.get_canvas_target(),
            images: self.last_output.images.clone(),
            generated: self.last_output.annotations.clone(),
            labels: self.get_annotation_labels(),
            is_current: self.output_is_current,
        }
    }

    /// Publish annotation changes with their existing image plane.
    fn refresh_annotation_view(&self) {
        if !self.last_output.images.is_empty()
            && let Err(error) = self.publish_output_frame()
        {
            self.report_error("Annotation view failed", &error);
        }
    }

    /// Release any obsolete gesture owner, refresh the displayed frame, and snap if requested.
    fn finish_annotation_edit(
        &mut self,
        previous_mode: Option<ManualAnnotationTool>,
        previous_input_revision: u64,
        snap_to: Option<ImagePoint>,
    ) {
        if previous_mode != self.annotation_editor.get_mode()
            || previous_input_revision != self.annotation_editor.get_input_revision()
        {
            self.release_gesture_owner();
        }
        self.refresh_annotation_view();
        if let Some(point) = snap_to
            && let (Some(x), Some(y)) = (point.x.to_f32(), point.y.to_f32())
        {
            let _ = self
                .output_sender
                .send(FrontendMessage::SnapToPosition(x, y));
        }
    }

    /// Validate the captured layer context before applying an annotation command.
    async fn apply_annotation_command(
        &mut self,
        target: CanvasTarget,
        command: AnnotationCommand,
        pending: &mut PendingProcessing,
    ) -> Result<()> {
        match &command {
            AnnotationCommand::ConvertToManual(_) => self.flush_processing(pending).await?,
            AnnotationCommand::Save {
                target: AnnotationLayerTarget::Generated(_),
                ..
            } => {
                self.flush_processing(pending).await?;
            }
            _ => {}
        }

        let current = self.get_canvas_target();
        let same_load = !self.last_output.images.is_empty()
            && current.load_generation == target.load_generation
            && current.grid == target.grid;
        let context_valid = match &command {
            AnnotationCommand::Load { .. } | AnnotationCommand::Save { .. } => same_load,
            _ => {
                same_load
                    && current.coordinates == target.coordinates
                    && current.process_revision == target.process_revision
            }
        };
        ensure!(
            context_valid,
            "The displayed annotation context changed. Try again on the current image."
        );
        if let AnnotationCommand::SetMode(Some(_)) = command {
            ensure!(
                self.get_labeling_tool().is_none(),
                "Finish labeling before activating another canvas tool"
            );
        }

        let previous_mode = self.annotation_editor.get_mode();
        let previous_input_revision = self.annotation_editor.get_input_revision();
        let context = self.build_annotation_context();
        let snap_to = self.annotation_editor.handle_command(command, &context)?;
        self.finish_annotation_edit(previous_mode, previous_input_revision, snap_to);
        Ok(())
    }

    /// Route a gesture or click to the manual annotation editor or the active labeling tool.
    fn route_canvas_input(&mut self, target: CanvasTarget, input: ToolInput) {
        if self.last_output.images.is_empty() || target != self.get_canvas_target() {
            return;
        }
        let labeling_id = self.get_labeling_tool();
        let labeling = labeling_id.and_then(|id| {
            self.tool_manager
                .tools
                .get(&id)
                .map(|tool| (id, tool))
        });
        let owner = match resolve_canvas_owner(
            &mut self.gesture_owner,
            labeling,
            self.annotation_editor.get_mode(),
            target,
            &input,
        ) {
            Ok(owner) => owner,
            Err(error) => {
                self.report_error("Canvas input failed", &error);
                return;
            }
        };
        let result = match owner {
            Some(GestureOwner::Manual) => {
                let previous_mode = self.annotation_editor.get_mode();
                let previous_input_revision = self.annotation_editor.get_input_revision();
                let context = self.build_annotation_context();
                self.annotation_editor
                    .handle_canvas_input(&input, &context)
                    .map(|()| {
                        self.finish_annotation_edit(previous_mode, previous_input_revision, None);
                    })
            }
            Some(GestureOwner::Tool(id)) if labeling_id == Some(id) => self
                .tool_manager
                .tools
                .get_mut(&id)
                .map_or(Ok(()), |tool| tool.handle_input(input)),
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.report_error("Canvas input failed", &error);
        }
    }

    /// Log an error and publish it as frontend feedback.
    fn report_error(&self, context: &str, error: &Error) {
        eprintln!("{context}: {error:#}");
        let _ = self
            .output_sender
            .send(FrontendMessage::error(format!("{context}: {error:#}")));
    }

    /// Mark output stale and discard every tool output cache.
    fn invalidate_output(&mut self) {
        self.output_is_current = false;
        for tool in self.tool_manager.tools.values_mut() {
            tool.invalidate_cached_output();
        }
    }

    /// Reject GPU failures and invalidate output before returning an error.
    fn ensure_no_stage_gpu_errors(&mut self, operation: &str) -> Result<()> {
        if let Some(error) = self.gpu.take_uncaptured_error() {
            self.invalidate_output();
            return Err(Error::new(error).context(operation.to_owned()));
        }
        if let Err(error) = self.gpu.ensure_device_availability(operation) {
            self.invalidate_output();
            return Err(error);
        }
        Ok(())
    }

    /// Drain uncaptured GPU errors and report them after invalidating output.
    fn ensure_no_remaining_gpu_errors(&mut self) {
        while let Some(error) = self.gpu.take_uncaptured_error() {
            self.invalidate_output();
            self.report_error("GPU failure", &error.into());
            self.finish_pipeline_activity();
        }
    }

    /// Tell the frontend that pipeline activity has ended, including background overlay work.
    fn finish_pipeline_activity(&mut self) {
        self.overlay_activity_shown = false;
        let _ = self.output_sender.send(FrontendMessage::PipelineFinished);
    }

    /// Show a tool's background overlay work as pipeline activity, as when it ran inside a
    /// pipeline stage, and end the activity once no enabled tool has overlay work pending.
    fn publish_overlay_activity(&mut self) {
        let pending = self
            .tool_manager
            .tools
            .values()
            .position(|tool| tool.is_enabled() && tool.has_pending_overlay());
        match pending {
            Some(index) if !self.overlay_activity_shown => {
                let Some(name) = self.tool_manager.get_tool_labels().into_iter().nth(index) else {
                    return;
                };
                self.overlay_activity_shown = true;
                let _ =
                    self.output_sender
                        .send(FrontendMessage::PipelineProgress(PipelineProgress {
                            stage: 0,
                            total: 1,
                            name,
                            planes: None,
                        }));
            }
            None if self.overlay_activity_shown => self.finish_pipeline_activity(),
            _ => {}
        }
    }

    /// Publish the merged tool overlays to the frontend.
    fn publish_overlays(&self) {
        let _ = self
            .output_sender
            .send(FrontendMessage::ReturnOverlays(self.collect_overlays()));
    }

    /// Warn once about every selected channel that left its tool's input since the last
    /// warning, naming the tool as the sidebar does when only one lost channels.
    fn publish_lost_channels_warning(&mut self) {
        let labels = self.tool_manager.get_tool_labels();
        let losses: Vec<_> = self
            .tool_manager
            .tools
            .values_mut()
            .zip(labels)
            .map(|(tool, label)| (label, tool.take_newly_lost_channels()))
            .filter(|(_, lost)| !lost.is_empty())
            .collect();
        let text = match losses.as_slice() {
            [] => return,
            [(label, lost)] => format!("{label}: {}", describe_lost_channels(lost)),
            _ => format!(
                "Selected channels are no longer in the input of {} tools",
                losses.len()
            ),
        };
        let _ = self
            .output_sender
            .send(FrontendMessage::LostChannelsWarning(text));
    }

    /// Publish tool events, lost-channel warnings, watched state changes, and updated overlays.
    fn publish_events(&mut self) {
        for (id, tool) in &mut self.tool_manager.tools {
            self.overlays_dirty |= tool.take_overlay_changes();
            for event in tool.drain_events() {
                let _ = self.output_sender.send(FrontendMessage::ToolEvent {
                    id: *id,
                    event: Box::new(event),
                });
            }
        }
        self.publish_lost_channels_warning();
        self.overlays_dirty |= self.tool_manager.publish();
        if mem::take(&mut self.overlays_dirty) {
            self.publish_overlays();
        }
    }

    /// Poll background work, reconcile tool changes, and run pending processing.
    async fn flush_processing(&mut self, pending: &mut PendingProcessing) -> Result<()> {
        for tool in self.tool_manager.tools.values_mut() {
            if let Err(error) = tool.poll_background() {
                eprintln!("Background task failed: {error:#}");
                let _ = self.output_sender.send(FrontendMessage::error(format!(
                    "Background task failed: {error}"
                )));
            }
        }
        self.tool_manager.reconcile(pending);
        for (index, tool) in self.tool_manager.tools.values_mut().enumerate() {
            if tool.reconcile_state() && tool.is_enabled() {
                pending.request_processing(index);
            }
        }
        let result = if let Some(index) = pending.take()
            && !self.input_images.is_empty()
        {
            let result = self.process_from(index).await;
            self.finish_pipeline_activity();
            result
        } else {
            Ok(())
        };
        self.publish_events();
        self.publish_overlay_activity();
        result
    }
}
