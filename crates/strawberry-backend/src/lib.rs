// wgpu auto-trait checks exceed the default compiler recursion depth.
#![recursion_limit = "256"]

use std::{
    collections::HashMap,
    mem,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use image::{ImageReader, RgbaImage};
use num_traits::ToPrimitive;
use tokio::sync::{broadcast, mpsc, watch};

use anyhow::{Context as _, anyhow, ensure};
use strawberry_processing::{
    GpuImageProcessor, colorspace::GpuColorspaceConverter, compositor::GpuCompositor,
};

// Import all types from strawberry-types
use strawberry_types::{
    AnnotationCommand, AnnotationGrid, AnnotationLayerKey, AnnotationLoadConfirmation,
    AutomaticSegmentationMessage, BackendToolType, CanvasTarget, CommandSender, Coordinates,
    Dimension, ExportScope, FrontendMessage, ImageArrangement, ImageCollection,
    ManualAnnotationTool, OutputFrame, PendingProcessing, PipelineCommand, PipelineData,
    PipelineObjectMessage, PipelineProgress, Shape, StageImages, ToolId, ToolInput,
    describe_lost_channels, overlay,
};

use annotations::{AnnotationContext, AnnotationEditor};
use stage::{CacheLookup, PassProgress};
use tools::{ToolManager, manager::ToolInstance};
use utils::file_io::ImageArchiveWriter;

mod annotations;
mod counter;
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
    /// Input geometry for each segmentation tool; used to validate that brush gestures target the grid the segmentation tool receives.
    segmentation_inputs: HashMap<ToolId, SegmentationInput>,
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GestureOwner {
    Manual,
    Segmentation(ToolId),
}

struct SegmentationInput {
    grid: AnnotationGrid,
    shape: Shape,
}

struct ProcessingPass {
    data: PipelineData,
    segmentation_inputs: HashMap<ToolId, SegmentationInput>,
}

impl ProcessingPass {
    /// Apply the annotation operation once after resolving this stage's pixel result.
    fn finish_stage(
        &mut self,
        id: ToolId,
        tool: &ToolInstance,
        output: Option<StageImages>,
    ) -> anyhow::Result<()> {
        let input = self.data.images.get_shape();
        if output.is_some() && tool.iam() == BackendToolType::AutomaticSegmentation {
            self.segmentation_inputs.insert(
                id,
                SegmentationInput {
                    grid: self.data.grid,
                    shape: input,
                },
            );
        }
        if let Some(output) = output {
            self.data.images = output.images;
            tool.process_annotations(&mut self.data, id, input, &output.derived);
        }
        self.data.validate_annotations()
    }
}

impl Pipeline {
    /// Create a new pipeline with the given tools
    /// # Errors
    /// Returns an error if configuration, image processing, file I/O, or communication fails.
    pub async fn new() -> anyhow::Result<(
        Self,
        CommandSender,
        broadcast::Receiver<FrontendMessage>,
        watch::Receiver<Option<OutputFrame>>,
    )> {
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (output_tx, output_rx) = broadcast::channel(1000);
        let (frame_tx, frame_rx) = watch::channel(None);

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
            segmentation_inputs: HashMap::new(),
            overlays_dirty: true,
            overlay_activity_shown: false,
            last_output: PipelineData::default(),
            process_revision: 0,
            view: Coordinates::default(),
            output_is_current: false,
            gpu: gpu_image_processor.clone(),
            fallback_compositor: GpuCompositor::new(gpu_image_processor.clone()).await?,
            colorspace_converter: GpuColorspaceConverter::new(gpu_image_processor).await?,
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
    ) -> anyhow::Result<usize> {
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
    async fn process_from(&mut self, start_index: usize) -> anyhow::Result<()> {
        self.output_is_current = false;
        let start_time = Instant::now();
        ensure!(!self.input_images.is_empty(), "No input images provided");

        let mut pass = ProcessingPass {
            data: PipelineData {
                images: self.input_images.clone(),
                ..PipelineData::default()
            },
            segmentation_inputs: HashMap::new(),
        };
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
    fn commit_pass(&mut self, pass: ProcessingPass) -> anyhow::Result<()> {
        let revision = self
            .process_revision
            .checked_add(1)
            .context("Output revision exhausted")?;
        self.cancel_canvas_input();
        if self.last_output.grid != pass.data.grid {
            self.annotation_editor.clear_mode();
        }
        self.segmentation_inputs = pass.segmentation_inputs;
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
    fn get_displayed_image(&self) -> anyhow::Result<Arc<RgbaImage>> {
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
    fn publish_output_frame(&self) -> anyhow::Result<()> {
        self.output_frame_sender.send_replace(Some(OutputFrame {
            load_generation: self.load_generation,
            coordinates: self.view,
            shape: self.last_output.images.get_shape(),
            image: self.get_displayed_image()?,
            grid: self.last_output.grid,
            process_revision: self.process_revision,
            annotation_input_revision: self.annotation_editor.input_revision(),
            annotations: Arc::new(self.annotation_editor.snapshot(&AnnotationContext {
                target: self.canvas_target(),
                images: &self.last_output.images,
                generated: &self.last_output.annotations,
                labels: &self.annotation_labels(),
                is_current: self.output_is_current,
            })),
            segmentation_labeling: self.labeling_tool().is_some(),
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
    async fn composite_displayed_position(&self) -> anyhow::Result<Arc<RgbaImage>> {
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
    async fn convert_output_plane(&mut self, image: &RgbaImage) -> anyhow::Result<RgbaImage> {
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
    async fn save_output(&mut self, file: &Path, scope: ExportScope) -> anyhow::Result<()> {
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
    #[expect(
        clippy::too_many_lines,
        reason = "Keep ordered command dispatch and its processing barriers together"
    )]
    pub async fn process_commands(&mut self) -> anyhow::Result<()> {
        self.ensure_no_remaining_gpu_errors();
        let commands: Vec<_> =
            std::iter::from_fn(|| self.command_receiver.try_recv().ok()).collect();
        let mut pending_processing_from = PendingProcessing::default();
        for cmd in commands {
            let previous_labeling = self.labeling_tool();
            match cmd {
                PipelineCommand::Load {
                    files,
                    arrangement,
                    confirmed_annotations,
                    reply,
                } => {
                    let result = self.load_images(&files, &arrangement, confirmed_annotations);
                    if result.is_ok() {
                        pending_processing_from.request_processing(0);
                    } else {
                        self.finish_pipeline_activity();
                    }
                    self.complete_operation(reply, result, None);
                }
                PipelineCommand::AddTool { kind, reply } => {
                    let result = self
                        .tool_manager
                        .add_tool(&kind, self.view.position())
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
                PipelineCommand::RemoveTool(id) => {
                    if self.gesture_owner == Some(GestureOwner::Segmentation(id)) {
                        self.cancel_canvas_input();
                    }
                    self.tool_manager.remove_tool(id);
                }
                PipelineCommand::MoveTool { id, before } => {
                    if let Some(index) = self.tool_manager.move_tool(id, before) {
                        pending_processing_from.request_processing(index);
                    }
                }
                PipelineCommand::SelectTool(id) => self.tool_manager.select(id),
                PipelineCommand::ToggleToolChannel { id, channel } => {
                    match self.tool_manager.toggle_channel(id, channel) {
                        Ok(Some(index)) => pending_processing_from.request_processing(index),
                        Ok(None) => {}
                        Err(error) => self.report_error("Channel selection failed", &error),
                    }
                }
                PipelineCommand::DismissLostChannels(id) => {
                    self.tool_manager.dismiss_lost_channels(id);
                }
                PipelineCommand::SetEnabled { id, enabled } => {
                    if let Some(tool) = self.tool_manager.tools.get_mut(&id) {
                        tool.set_enabled(enabled);
                        if !enabled {
                            tool.cancel_interaction();
                            if self.gesture_owner == Some(GestureOwner::Segmentation(id)) {
                                self.gesture_owner = None;
                            }
                        }
                    }
                }
                PipelineCommand::ToolMessage { id, message } => {
                    let enter_labeling = matches!(
                        message,
                        PipelineObjectMessage::AutomaticSegmentationMessage(
                            AutomaticSegmentationMessage::SetTraining(true)
                        )
                    );
                    if let Some(tool) = self.tool_manager.tools.get_mut(&id) {
                        match tool.handle_message(message) {
                            Ok(()) if enter_labeling && tool.is_labeling() => {
                                self.tool_manager.select(Some(id));
                            }
                            Ok(()) if !tool.is_enabled() => {
                                tool.cancel_interaction();
                                if self.gesture_owner == Some(GestureOwner::Segmentation(id)) {
                                    self.gesture_owner = None;
                                }
                            }
                            Err(error) => self.report_error("Tool command failed", &error),
                            Ok(()) => {}
                        }
                    }
                }
                PipelineCommand::SubscribePipeline(reply) => {
                    self.overlays_dirty |= self.tool_manager.publish();
                    let _ = reply.send(self.tool_manager.subscribe_pipeline_state());
                }
                PipelineCommand::SubscribeTool { id, reply } => {
                    self.overlays_dirty |= self.tool_manager.publish();
                    let _ = reply.send(
                        self.tool_manager
                            .tools
                            .get(&id)
                            .map(ToolInstance::subscribe_state),
                    );
                }
                PipelineCommand::SavePipeline { path, reply } => {
                    let result = self.tool_manager.save_pipeline(&path);
                    self.complete_operation(reply, result, Some("Pipeline saved"));
                }
                PipelineCommand::LoadPipeline { path, cli, reply } => {
                    let result = self
                        .tool_manager
                        .load_pipeline(&path, cli, self.view.position())
                        .await;
                    if result.is_ok() {
                        self.cancel_canvas_input();
                        for tool in self.tool_manager.tools.values_mut() {
                            if !self.input_images.is_empty() {
                                tool.replace_input(self.input_images.get_shape());
                            }
                        }
                        pending_processing_from.request_processing(0);
                    }
                    self.complete_operation(reply, result, Some("Pipeline loaded"));
                }
                PipelineCommand::SaveOutput { path, scope, reply } => {
                    let result = match self.flush_processing(&mut pending_processing_from).await {
                        Ok(()) => self.save_output(&path, scope).await,
                        Err(error) => Err(error),
                    };
                    // Save replies already produce GUI feedback, unlike background processing.
                    if let Err(error) = &result {
                        eprintln!("Image save failed: {error:#}");
                    }
                    let _ = reply.send(result.map_err(|e| format!("{e:#}")));
                }
                PipelineCommand::Annotations {
                    target,
                    command,
                    reply,
                } => {
                    let success = match command {
                        AnnotationCommand::Save { .. } => Some("Annotations saved"),
                        AnnotationCommand::Load { .. } => Some("Annotations loaded"),
                        _ => None,
                    };
                    let result = self
                        .apply_annotation_command(target, command, &mut pending_processing_from)
                        .await;
                    if let Err(error) = &result {
                        self.report_error("Annotation action failed", error);
                    } else if let Some(success) = success {
                        let _ = self.output_sender.send(FrontendMessage::success(success));
                    }
                    let _ = reply.send(result.map_err(|error| format!("{error:#}")));
                }
                PipelineCommand::SelectView {
                    coordinates,
                    load_generation,
                } => {
                    if load_generation == self.load_generation
                        && let Err(error) = self.select_view(coordinates)
                    {
                        self.report_error("Image selection failed", &error);
                    }
                }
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
            let labeling = self.labeling_tool();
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

    /// Report a file operation result and send its command reply.
    fn complete_operation(
        &self,
        reply: strawberry_types::CommandResult,
        result: anyhow::Result<()>,
        success: Option<&str>,
    ) {
        match &result {
            Ok(()) => {
                if let Some(text) = success {
                    let _ = self.output_sender.send(FrontendMessage::success(text));
                }
            }
            Err(error) => self.report_error("File operation failed", error),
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
    ) -> anyhow::Result<()> {
        if let Some(confirmation) = self
            .annotation_editor
            .load_confirmation(self.load_generation)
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
        self.gesture_owner = None;
        self.annotation_editor = AnnotationEditor::default();
        self.segmentation_inputs.clear();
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
    fn select_view(&mut self, coordinates: Coordinates) -> anyhow::Result<()> {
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
    const fn canvas_target(&self) -> CanvasTarget {
        CanvasTarget {
            load_generation: self.load_generation,
            grid: self.last_output.grid,
            coordinates: self.view,
            process_revision: self.process_revision,
            annotation_input_revision: self.annotation_editor.input_revision(),
        }
    }

    /// Identify the selected segmentation stage when training owns the canvas.
    fn labeling_tool(&self) -> Option<ToolId> {
        self.tool_manager.selected_tool.filter(|id| {
            self.tool_manager
                .tools
                .get(id)
                .is_some_and(|tool| tool.is_labeling())
        })
    }

    /// Cancel active gestures and drop any unpaired tracing click.
    fn cancel_canvas_input(&mut self) {
        if let Some(GestureOwner::Segmentation(id)) = self.gesture_owner.take()
            && let Some(tool) = self.tool_manager.tools.get_mut(&id)
        {
            tool.cancel_interaction();
        }
        self.annotation_editor.cancel_input();
    }

    /// Look up the same instance names used in the Pipeline tab.
    fn annotation_labels(&self) -> Vec<(ToolId, String)> {
        self.tool_manager
            .tools
            .keys()
            .copied()
            .zip(self.tool_manager.get_tool_labels())
            .collect()
    }

    /// Publish annotation changes with their existing image plane.
    fn refresh_annotation_view(&self) {
        if !self.last_output.images.is_empty()
            && let Err(error) = self.publish_output_frame()
        {
            self.report_error("Annotation view failed", &error);
        }
    }

    /// Apply one command to the annotation editor using the displayed image context.
    fn edit_annotations(
        &mut self,
        apply: impl FnOnce(
            &mut AnnotationEditor,
            &AnnotationContext<'_>,
        ) -> anyhow::Result<Option<(u64, u64)>>,
    ) -> anyhow::Result<()> {
        let previous_mode = self.annotation_editor.mode();
        let target = self.canvas_target();
        let labels = self.annotation_labels();
        let point = apply(
            &mut self.annotation_editor,
            &AnnotationContext {
                target,
                images: &self.last_output.images,
                generated: &self.last_output.annotations,
                labels: &labels,
                is_current: self.output_is_current,
            },
        )?;
        if previous_mode != self.annotation_editor.mode()
            && self.gesture_owner == Some(GestureOwner::Manual)
        {
            self.gesture_owner = None;
        }
        self.refresh_annotation_view();
        if let Some((x, y)) = point
            && let (Some(x), Some(y)) = (x.to_f32(), y.to_f32())
        {
            let _ = self
                .output_sender
                .send(FrontendMessage::SnapToPosition(x, y));
        }
        Ok(())
    }

    /// Check the captured layer context before editing or resolving a file operation.
    async fn apply_annotation_command(
        &mut self,
        target: CanvasTarget,
        command: AnnotationCommand,
        pending: &mut PendingProcessing,
    ) -> anyhow::Result<()> {
        let is_file = matches!(
            command,
            AnnotationCommand::Load { .. } | AnnotationCommand::Save { .. }
        );
        let is_generated = match &command {
            AnnotationCommand::ConvertToManual(_) => true,
            AnnotationCommand::Save { target, .. } => {
                matches!(target.layer, AnnotationLayerKey::Generated(_))
            }
            _ => false,
        };
        if is_generated {
            self.flush_processing(pending).await?;
        }
        let current = self.canvas_target();
        ensure!(
            !self.last_output.images.is_empty()
                && current.load_generation == target.load_generation
                && current.grid == target.grid
                && (is_file
                    || (current.coordinates == target.coordinates
                        && current.process_revision == target.process_revision)),
            "The displayed annotation context changed. Try again on the current image."
        );
        ensure!(
            !matches!(command, AnnotationCommand::SetMode(Some(_)))
                || self.labeling_tool().is_none(),
            "Finish segmentation labeling before activating another canvas tool"
        );
        self.edit_annotations(|editor, context| editor.handle(command, context))
    }

    /// Route a gesture to the manual editor or the active segmentation brush.
    fn route_canvas_input(&mut self, target: CanvasTarget, input: ToolInput) {
        if self.last_output.images.is_empty() || target != self.canvas_target() {
            return;
        }
        let labeling = self.labeling_tool();
        let owner = match input {
            ToolInput::InteractionStart(..) => {
                self.gesture_owner = if let Some(id) = labeling {
                    if !self.segmentation_inputs.get(&id).is_some_and(|input| {
                        input.grid == target.grid
                            && input.shape.contains_position(target.coordinates.position())
                    }) {
                        self.report_error(
                            "Canvas input failed",
                            &anyhow!("Segmentation labeling requires the tool's input grid"),
                        );
                        return;
                    }
                    Some(GestureOwner::Segmentation(id))
                } else if self.annotation_editor.mode() == Some(ManualAnnotationTool::LassoCounts) {
                    Some(GestureOwner::Manual)
                } else {
                    None
                };
                self.gesture_owner
            }
            ToolInput::InteractionMove(..) => self.gesture_owner,
            ToolInput::InteractionEnd => self.gesture_owner.take(),
            ToolInput::HandleClick(..)
                if labeling.is_none() && self.annotation_editor.mode().is_some() =>
            {
                Some(GestureOwner::Manual)
            }
            _ => None,
        };
        let result = match owner {
            Some(GestureOwner::Manual) => self.edit_annotations(|editor, context| {
                match input {
                    ToolInput::HandleClick(x, y) => editor.click(context, x, y)?,
                    ToolInput::InteractionStart(x, y) => editor.start_gesture(context, x, y)?,
                    ToolInput::InteractionMove(x, y) => editor.move_gesture(context, x, y)?,
                    ToolInput::InteractionEnd => editor.end_gesture(context)?,
                    ToolInput::Message(_) => {}
                }
                Ok(None)
            }),
            Some(GestureOwner::Segmentation(id)) if labeling == Some(id) => self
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
    fn report_error(&self, context: &str, error: &anyhow::Error) {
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
    fn ensure_no_stage_gpu_errors(&mut self, operation: &str) -> anyhow::Result<()> {
        if let Some(error) = self.gpu.take_uncaptured_error() {
            self.invalidate_output();
            return Err(anyhow::Error::new(error).context(operation.to_owned()));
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
                if matches!(event, FrontendMessage::SnapToPosition(..))
                    && self.tool_manager.selected_tool != Some(*id)
                {
                    continue;
                }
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
    async fn flush_processing(&mut self, pending: &mut PendingProcessing) -> anyhow::Result<()> {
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
