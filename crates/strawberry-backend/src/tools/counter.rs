use super::{annotation_author::AnnotationAuthor, base::ToolEvents, cache::ToolCache};
use anyhow::{Context as _, anyhow, ensure};
use num_traits::ToPrimitive;
use strawberry_types::RgbaColor;

use std::{collections::HashMap, mem, sync::Arc};

use crate::annotations::render_count;
use crate::counter::fitting::{find_counts_within_polygon, ramer_douglas_peucker_closed};

use crate::counter::io::read_marker_file;

use crate::utils::binary_image::BinaryImageWrapper;
use async_trait::async_trait;
use image::RgbaImage;
use lutz::{Pixel, lutz};
use strawberry_types::overlay::{OverlayElement, ToolOverlay};
use strawberry_types::{
    AnnotationLayer, AnnotationRecords, AnnotationView, BackendToolType, CountAnnotations,
    CountData, CountMessage, CounterMode, CounterState, CounterTool, FrontendMessage,
    ImageAnnotations, ImageCollection, PerPosition, PipelineData, PipelineObjectMessage,
    PlaneProgressExt, Position, PositionCounts, ReportPlaneProgress, Shape, StageImages,
    ToolBackend, ToolInput, ToolState,
};

/// Distance in pixels from a click within which the delete tool removes counts.
const DELETE_RADIUS: u64 = 6;

pub struct Counter {
    pub state: CounterState,
    pub events: ToolEvents,
    pub cache: ToolCache<CounterState>,
    pub lasso_points: Vec<(u64, u64)>,
    pub is_lasso_dragging: bool,
    overlays_dirty: bool,
    annotations: AnnotationAuthor<PositionCounts>,
}

/// Find the centroid of every connected foreground blob in a binary image.
fn detect_blob_centroids(image: &RgbaImage) -> anyhow::Result<Vec<CountData>> {
    let binary_wrapper = BinaryImageWrapper::new(image, 128);
    //TODO: move to gpu
    lutz::<BinaryImageWrapper, Vec<Pixel>>(binary_wrapper)
        .filter(|blob_pixels| !blob_pixels.is_empty())
        .map(|blob_pixels| {
            let sum_x: u64 = blob_pixels.iter().map(|p| u64::from(p.x)).sum();
            let sum_y: u64 = blob_pixels.iter().map(|p| u64::from(p.y)).sum();
            let count = u64::try_from(blob_pixels.len())?;
            Ok(CountData {
                position: (
                    sum_x.checked_div(count).unwrap_or_default(),
                    sum_y.checked_div(count).unwrap_or_default(),
                ),
                size: u16::try_from(blob_pixels.len()).unwrap_or(u16::MAX),
            })
        })
        .collect()
}

#[async_trait]
impl ToolBackend for Counter {
    /// Return and clear queued frontend events.
    fn drain_events(&mut self) -> Vec<FrontendMessage> {
        self.events.drain()
    }
    /// Expose mutable settings for pipeline persistence.
    fn persisted_state_mut(&mut self) -> Option<&mut dyn strawberry_types::PersistedState> {
        Some(&mut self.state)
    }
    /// Cancel the active canvas interaction.
    fn cancel_interaction(&mut self) {
        self.overlays_dirty |= self.is_lasso_dragging && self.lasso_points.len() > 1;
        self.lasso_points.clear();
        self.is_lasso_dragging = false;
    }
    /// Drop the previous images' counts, which may lie on slices the new images lack, and
    /// number positions by the new images' shape; count types are settings and stay.
    fn replace_input(&mut self, shape: Shape) {
        self.state.counts.clear();
        self.annotations = AnnotationAuthor::default();
        self.state.shape = shape;
        self.state.review_current_index = 0;
    }
    /// Place, review, and show counts on the given position.
    fn select_position(&mut self, position: Position) {
        self.state.counts.select(position);
        self.annotations.select_position(position);
        self.state.review_current_index = 0;
    }
    /// Adopt the counts shown for review and update their editability status after a successful pipeline pass.
    fn adopt_annotation_view(&mut self, view: AnnotationView<'_>) {
        if self
            .annotations
            .commit(&mut self.state.counts, &view, |records| match records {
                AnnotationRecords::Counts(layer) => Some(&layer.counts),
                AnnotationRecords::Traces(_) => None,
            })
        {
            self.cancel_interaction();
            self.state.review_current_index = 0;
        }
        self.state.shape = view.input_shape;
        self.state.review_current_index = self
            .state
            .review_current_index
            .min(self.active_counts().len().saturating_sub(1));
    }

    /// Return whether authored counts or metadata need to be published again.
    fn take_annotation_changes(&mut self) -> bool {
        self.annotations.take_changes()
    }

    /// Return and clear the pending overlay change flag.
    fn take_overlay_changes(&mut self) -> bool {
        mem::take(&mut self.overlays_dirty)
    }
    /// Return whether this tool is enabled.
    fn is_enabled(&self) -> bool {
        self.state.is_enabled
    }

    /// Update whether this tool participates in the pipeline.
    fn set_enabled(&mut self, enabled: bool) {
        self.state.is_enabled = enabled;
    }
    /// Return a snapshot of the tool settings for subscribers.
    fn get_state(&self) -> ToolState {
        ToolState::CounterState(self.get_visible_state())
    }

    /// Detect connected components in each processed plane and return them with the cached run.
    async fn process_stage_images(
        &mut self,
        images: ImageCollection,
        report_planes: ReportPlaneProgress,
    ) -> anyhow::Result<StageImages> {
        let mut output = StageImages::new(images);
        if self.state.mode == CounterMode::Auto {
            let mut detected: HashMap<Position, Vec<CountData>> = HashMap::new();
            for (coordinates, plane) in output
                .images
                .get_shape()
                .coordinates()
                .zip(output.images.planes())
                .report_progress(report_planes)
            {
                detected
                    .entry(coordinates.position())
                    .or_default()
                    .extend(detect_blob_centroids(plane)?);
            }
            output.derived.detections = Some(Arc::new(detected));
        }
        Ok(output)
    }

    /// Contribute authored counts and the measurements available for this image stage.
    fn process_annotations(
        &self,
        data: &mut PipelineData,
        id: strawberry_types::ToolId,
        _: Shape,
        derived: &ImageAnnotations,
    ) {
        let mut counts = self.annotations.get_records(data.grid, &self.state.counts);
        let detections = derived.detections.as_deref();
        if let Some(detections) = detections {
            for (&position, values) in detections {
                counts.get_position_mut(position).auto.clone_from(values);
            }
        }
        data.annotations.push(AnnotationLayer::new(
            id,
            AnnotationRecords::Counts(CountAnnotations {
                counts,
                mode: self.state.mode,
                names: self.state.count_type_names.clone(),
                visibility: self.state.count_type_visibility.clone(),
                measured: detections.is_some(),
                active_type: self.state.active_count_type,
            }),
        ));
    }

    /// Apply tool commands and canvas input to this instance.
    #[expect(
        clippy::too_many_lines,
        reason = "Command dispatch as one function is cleaner"
    )]
    fn handle_input(&mut self, message: ToolInput) -> anyhow::Result<()> {
        match message {
            ToolInput::HandleClick(x, y) => {
                if !self.state.is_enabled {
                    return Ok(());
                }
                if self.annotations.read_only {
                    if matches!(
                        self.state.active_tool,
                        Some(CounterTool::Place | CounterTool::Delete)
                    ) {
                        self.annotations.ensure_editable()?;
                    }
                    return Ok(());
                }
                if let Some(id) = self.state.active_count_type
                    && matches!(
                        self.state.active_tool,
                        Some(CounterTool::Place | CounterTool::Delete)
                    )
                {
                    self.annotations.mark_changed();
                    let counts = self
                        .state
                        .counts
                        .get_selected_mut()
                        .manual
                        .entry(id)
                        .or_default();
                    match self.state.active_tool {
                        Some(CounterTool::Place) => {
                            counts.push(CountData {
                                position: (x, y),
                                size: 0,
                            });
                        }
                        Some(CounterTool::Delete) => {
                            counts.retain(|count| {
                                let dx = count.position.0.abs_diff(x);
                                let dy = count.position.1.abs_diff(y);
                                // Compare squared distances to avoid signed conversion and overflow.
                                dx > DELETE_RADIUS
                                    || dy > DELETE_RADIUS
                                    || dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
                                        > DELETE_RADIUS.saturating_mul(DELETE_RADIUS)
                            });
                        }
                        _ => {}
                    }
                }
            }
            ToolInput::InteractionStart(x, y) => {
                if !self.state.is_enabled {
                    return Ok(());
                }
                if self.state.active_tool == Some(CounterTool::LassoDelete) {
                    self.annotations.ensure_editable()?;
                    self.cancel_interaction();
                    self.is_lasso_dragging = true;
                    self.lasso_points.push((x, y));
                }
            }
            ToolInput::InteractionMove(x, y) => {
                if self.is_lasso_dragging && self.lasso_points.last() != Some(&(x, y)) {
                    self.lasso_points.push((x, y));
                    self.overlays_dirty = true;
                }
            }
            ToolInput::InteractionEnd => {
                if self.is_lasso_dragging && !self.lasso_points.is_empty() {
                    let polygon = ramer_douglas_peucker_closed(self.lasso_points.clone());
                    self.delete_counts_inside(&polygon);
                    self.cancel_interaction();
                }
            }
            ToolInput::Message(message) => {
                let PipelineObjectMessage::CountMessage(count_message) = message else {
                    return Ok(());
                };
                match count_message {
                    CountMessage::NewCountType(id) => {
                        self.annotations.mark_changed();
                        self.state.count_type_visibility.insert(id, true);
                        self.state.count_type_names.insert(id, format!("Type {id}"));
                        self.state.active_count_type = Some(id);
                    }
                    CountMessage::DeletionLasso(points) => {
                        self.annotations.ensure_editable()?;
                        let polygon = ramer_douglas_peucker_closed(points);
                        self.delete_counts_inside(&polygon);
                    }
                    CountMessage::SetActiveCountType(id) => {
                        self.annotations.mark_changed();
                        self.state.active_count_type = Some(id);
                        // The review cursor is per-tool, not per-type; reset it so
                        // it can't dangle past the end of a shorter list.
                        self.state.review_current_index = 0;
                    }
                    CountMessage::SetActiveTool(tool) => {
                        self.state.active_tool = tool;
                    }
                    CountMessage::DeleteCountType(id) => {
                        self.annotations.mark_changed();
                        for counts in self
                            .state
                            .counts
                            .values_mut()
                            .chain(self.annotations.other_records_mut())
                        {
                            counts.manual.remove(&id);
                        }
                        self.state.count_type_visibility.remove(&id);
                        self.state.count_type_names.remove(&id);
                        // Never let active_count_type dangle
                        if self.state.active_count_type == Some(id) {
                            self.state.active_count_type =
                                self.state.count_type_names.keys().min().copied();
                            self.state.review_current_index = 0;
                        }
                    }
                    CountMessage::ToggleCountTypeVisibility(id) => {
                        self.annotations.mark_changed();
                        let current_visibility =
                            self.state.count_type_visibility.get(&id).unwrap_or(&true);
                        self.state
                            .count_type_visibility
                            .insert(id, !current_visibility);
                    }
                    CountMessage::SetMode(new_mode) => {
                        self.annotations.mark_changed();
                        self.state.mode = new_mode;
                    }
                    CountMessage::LoadCounts(file, placement, selection) => {
                        self.annotations.ensure_selection(selection)?;
                        match read_marker_file(&file).and_then(|marker_file| {
                            marker_file.apply_to_counter_state(&mut self.state, placement)
                        }) {
                            Ok(()) => {
                                self.annotations.mark_changed();
                                self.events.emit(FrontendMessage::success(
                                    "Counts loaded successfully!".to_string(),
                                ));
                            }
                            Err(e) => {
                                eprintln!("Failed to load counts from {}: {e}", file.display());
                                self.events.emit(FrontendMessage::error(format!(
                                    "Failed to load counts: {e}"
                                )));
                            }
                        }
                    }
                    CountMessage::CopyToManual => {
                        self.annotations.ensure_editable()?;
                        self.annotations.mark_changed();
                        // `len()` collides with existing ids once types have
                        // been deleted; pick the first genuinely free id.
                        let new_key = (0..=u16::MAX)
                            .find(|k| !self.state.count_type_names.contains_key(k))
                            .ok_or_else(|| anyhow!("No count type IDs available"))?;
                        // Automatic counting covers every position, so every position's counts are copied.
                        for (position, counts) in self.annotations.visible.iter() {
                            self.state
                                .counts
                                .get_position_mut(position)
                                .manual
                                .insert(new_key, counts.auto.clone());
                        }
                        self.state.count_type_visibility.insert(new_key, true);
                        self.state
                            .count_type_names
                            .insert(new_key, format!("Type {new_key}"));
                        self.state.mode = CounterMode::Manual;
                        self.state.active_count_type = Some(new_key);
                        self.state.review_current_index = 0;
                    }
                    CountMessage::ReviewNavigatePrevious => {
                        let counts_len = self.active_counts().len();
                        if counts_len > 0 {
                            // Clamp: the cursor can be stale when counts were
                            // trimmed outside review (Delete tool, lasso).
                            let current_index = self
                                .state
                                .review_current_index
                                .min(counts_len.saturating_sub(1));
                            self.state.review_current_index = if current_index == 0 {
                                counts_len.saturating_sub(1)
                            } else {
                                current_index.saturating_sub(1)
                            };
                            self.snap_to_reviewed_count()?;
                        }
                    }
                    CountMessage::ReviewNavigateNext => {
                        let counts_len = self.active_counts().len();
                        if counts_len > 0 {
                            // Clamp: the cursor can be stale when counts were
                            // trimmed outside review (Delete tool, lasso).
                            let current_index = self
                                .state
                                .review_current_index
                                .min(counts_len.saturating_sub(1));
                            self.state.review_current_index = (current_index.saturating_add(1))
                                .checked_rem(counts_len)
                                .unwrap_or_default();
                            self.snap_to_reviewed_count()?;
                        }
                    }
                    CountMessage::DeleteCurrentCount(target) => {
                        self.annotations.ensure_selection(target.selection)?;
                        ensure!(
                            self.state.active_count_type == Some(target.count_type)
                                && self.state.review_current_index == target.index,
                            "The reviewed count changed"
                        );
                        if let Some(active_count_type) = self.state.active_count_type
                            && let Some(counts) = self
                                .state
                                .counts
                                .get_selected_mut()
                                .manual
                                .get_mut(&active_count_type)
                            && target.index < counts.len()
                        {
                            counts.remove(target.index);
                            self.annotations.mark_changed();
                            self.state.review_current_index =
                                target.index.min(counts.len().saturating_sub(1));
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Return the backend tool kind for this instance.
    fn iam(&self) -> BackendToolType {
        BackendToolType::Counter
    }

    crate::impl_tool_cache!();

    /// Build the canvas overlays for the selected position's counts.
    fn get_overlays(&self, id: strawberry_types::ToolId) -> Option<crate::overlay::ToolOverlay> {
        // Only the overlay is rounded to f32; stored count positions remain exact integers.
        if !self.state.is_enabled {
            return None;
        }

        let mut elements = Vec::new();

        if self.state.active_tool == Some(CounterTool::Review)
            && self
                .state
                .active_count_type
                .is_none_or(|kind| self.state.count_type_visibility.get(&kind) != Some(&false))
            && let Some(count) = self.active_counts().get(self.state.review_current_index)
        {
            elements.extend(render_count(
                count.position,
                RgbaColor::new(255, 213, 0, 255),
            ));
        }

        // Lasso points (during drag)
        if self.is_lasso_dragging && self.lasso_points.len() > 1 {
            for point in &self.lasso_points {
                elements.push(OverlayElement::Point {
                    x: point.0.to_f32()?,
                    y: point.1.to_f32()?,
                    radius: 2.0,
                    color: RgbaColor::new(255, 0, 0, 255), // Red
                });
            }
        }

        Some(ToolOverlay {
            tool_id: id,
            z_order: 100, // High priority - on top
            elements,
        })
    }
}

impl Counter {
    /// Construct the tool with its initial settings and required resources.
    #[must_use]
    pub fn new(events: ToolEvents) -> Self {
        let state = CounterState {
            is_enabled: false,
            counts: PerPosition::default(),
            annotation_read_only: false,
            annotation_revision: 0,
            shape: Shape::SINGLE_PLANE,
            mode: CounterMode::Manual,
            active_tool: None,
            active_count_type: None,
            review_current_index: 0,
            count_type_visibility: HashMap::new(),
            count_type_names: HashMap::new(),
        };
        Self {
            state: state.clone(),
            events,
            cache: ToolCache::new(&state),
            lasso_points: Vec::new(),
            is_lasso_dragging: false,
            overlays_dirty: false,
            annotations: AnnotationAuthor::default(),
        }
    }

    /// Return the final layer and its edit permissions for the tool panel.
    fn get_visible_state(&self) -> CounterState {
        let mut state = self.state.clone();
        state.annotation_read_only = self.annotations.read_only;
        state.annotation_revision = self.annotations.revision;
        state.counts = self.annotations.visible.clone();
        state
    }

    /// Return the visible position's counts of the active type.
    fn active_counts(&self) -> &[CountData] {
        self.state
            .active_count_type
            .and_then(|id| self.annotations.visible.get_selected()?.manual.get(&id))
            .map_or(&[], Vec::as_slice)
    }

    /// Delete the active type's counts on the selected position that lie inside a lasso polygon.
    fn delete_counts_inside(&mut self, polygon: &[(u64, u64)]) {
        if let Some(id) = self.state.active_count_type
            && let Some(counts) = self.state.counts.get_selected_mut().manual.get_mut(&id)
        {
            *counts = find_counts_within_polygon(polygon, mem::take(counts));
            self.annotations.mark_changed();
        }
    }

    /// Center the viewer on the count under the review cursor, if there is one.
    fn snap_to_reviewed_count(&self) -> anyhow::Result<()> {
        if let Some(count) = self.active_counts().get(self.state.review_current_index) {
            self.events.emit(FrontendMessage::SnapToPosition(
                count
                    .position
                    .0
                    .to_f32()
                    .context("Count coordinate cannot be displayed")?,
                count
                    .position
                    .1
                    .to_f32()
                    .context("Count coordinate cannot be displayed")?,
            ));
        }
        Ok(())
    }
}
