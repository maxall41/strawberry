use super::{annotation_author::AnnotationAuthor, base::ToolEvents, cache::ToolCache};
use strawberry_types::RgbaColor;

use crate::{annotations::pixel_center, nervetracer::io::import_nervetracer_from_xml_file_into};
use std::mem;
use strawberry_processing::nervetracer::create_path;

use async_trait::async_trait;
use strawberry_types::{
    AnnotationLayer, AnnotationRecords, AnnotationView, BackendToolType, FrontendMessage,
    ImageAnnotations, ImageCollection, NerveTracerMessage, NerveTracerState, PipelineData,
    PipelineObjectMessage, Position, PositionTraces, ReportPlaneProgress, Shape, ToolBackend,
    ToolInput, ToolState,
    overlay::{OverlayElement, ToolOverlay},
};

pub struct NerveTracer {
    pub state: NerveTracerState,
    pub events: ToolEvents,
    pub cache: ToolCache<NerveTracerState>,
    annotations: AnnotationAuthor<PositionTraces>,
    committed_input: Option<ImageCollection>,
}

#[async_trait]
impl ToolBackend for NerveTracer {
    /// Return and clear queued frontend events.
    fn drain_events(&mut self) -> Vec<FrontendMessage> {
        self.events.drain()
    }
    /// Cancel the active canvas interaction.
    fn cancel_interaction(&mut self) {
        self.state.first_point = None;
    }
    /// Drop the previous images' traces, which may lie on slices the new images lack, and
    /// number positions by the new images' shape.
    fn replace_input(&mut self, shape: Shape) {
        self.state.traces.clear();
        self.annotations = AnnotationAuthor::default();
        self.committed_input = None;
        self.state.shape = shape;
    }
    /// Trace on, and show the paths of, the given position.
    fn select_position(&mut self, position: Position) {
        self.state.traces.select(position);
        self.annotations.select_position(position);
    }
    /// Adopt the final nerve trace layer produced by the pipeline after a successful pipeline pass.
    fn adopt_annotation_view(&mut self, view: AnnotationView<'_>) {
        if self
            .annotations
            .commit(&mut self.state.traces, &view, |records| match records {
                AnnotationRecords::Traces(traces) => Some(traces),
                AnnotationRecords::Counts(_) => None,
            })
        {
            self.cancel_interaction();
        }
        self.state.shape = view.input_shape;
        self.committed_input = self.cache.get_input().cloned();
    }

    /// Return whether authored trace records need to be published again.
    fn take_annotation_changes(&mut self) -> bool {
        self.annotations.take_changes()
    }

    /// Contribute committed paths and completed draft segments on this stage's input grid.
    fn process_annotations(
        &self,
        data: &mut PipelineData,
        id: strawberry_types::ToolId,
        _: Shape,
        _: &ImageAnnotations,
    ) {
        let traces = self.annotations.get_records(data.grid, &self.state.traces);
        data.annotations
            .push(AnnotationLayer::new(id, AnnotationRecords::Traces(traces)));
    }

    /// Return whether this tool is enabled.
    fn is_enabled(&self) -> bool {
        self.state.is_enabled
    }

    /// Expose mutable settings for pipeline persistence.
    fn persisted_state_mut(&mut self) -> Option<&mut dyn strawberry_types::PersistedState> {
        Some(&mut self.state)
    }
    /// Update whether this tool participates in the pipeline.
    fn set_enabled(&mut self, enabled: bool) {
        self.state.is_enabled = enabled;
    }
    /// Return a snapshot of the tool settings for subscribers.
    fn get_state(&self) -> ToolState {
        ToolState::NerveTracerState(self.get_visible_state())
    }

    /// Remember the images for tracing and keep the traced channel within their channels.
    async fn process(
        &mut self,
        images: &mut ImageCollection,
        _report_planes: ReportPlaneProgress,
    ) -> anyhow::Result<()> {
        let channels = images.get_shape().c;
        if self.state.selected_channel >= channels && channels > 0 {
            self.state.selected_channel = channels.saturating_sub(1);
        }
        self.cache.remember_input(images);
        Ok(())
    }

    /// Apply tool commands and canvas input to this instance.
    fn handle_input(&mut self, message: ToolInput) -> anyhow::Result<()> {
        match message {
            ToolInput::HandleClick(x, y) => {
                self.annotations.ensure_editable()?;
                self.trace_to_point((x, y));
            }

            ToolInput::Message(PipelineObjectMessage::NerveTracerMessage(message)) => match message
            {
                NerveTracerMessage::CommitCurrentPathSegments(selection) => {
                    self.annotations.ensure_selection(selection)?;
                    self.annotations.mark_changed();
                    let traces = self.state.traces.get_selected_mut();
                    let segments = mem::take(&mut traces.current_path_segments);
                    traces.paths.push(segments);
                }
                NerveTracerMessage::DeletePath(id, selection) => {
                    self.annotations.ensure_selection(selection)?;
                    self.annotations.mark_changed();
                    let paths = &mut self.state.traces.get_selected_mut().paths;
                    if id < paths.len() {
                        paths.remove(id);
                    }
                }
                NerveTracerMessage::DeletePathSegmentInCommitedPath(
                    path_id,
                    segment_id,
                    selection,
                ) => {
                    self.annotations.ensure_selection(selection)?;
                    self.annotations.mark_changed();
                    if let Some(path) = self.state.traces.get_selected_mut().paths.get_mut(path_id)
                        && segment_id < path.len()
                    {
                        path.remove(segment_id);
                    }
                }
                NerveTracerMessage::DeleteUncomittedPathSegment(id, selection) => {
                    self.annotations.ensure_selection(selection)?;
                    self.annotations.mark_changed();
                    let segments = &mut self.state.traces.get_selected_mut().current_path_segments;
                    if id < segments.len() {
                        segments.remove(id);
                    }
                }
                NerveTracerMessage::LoadTraces(path, placement, selection) => {
                    self.annotations.ensure_selection(selection)?;
                    match import_nervetracer_from_xml_file_into(&path, &mut self.state, placement) {
                        Ok(()) => {
                            self.annotations.mark_changed();
                            self.events.emit(FrontendMessage::success(
                                "Traces loaded successfully!".to_string(),
                            ));
                        }
                        Err(e) => {
                            eprintln!("Failed to load traces from {}: {e}", path.display());
                            self.events.emit(FrontendMessage::error(format!(
                                "Failed to load traces: {e}"
                            )));
                        }
                    }
                }
                NerveTracerMessage::SelectChannel(index) => {
                    self.state.selected_channel = index;
                }
            },
            _ => {}
        }

        Ok(())
    }

    /// Return the backend tool kind for this instance.
    fn iam(&self) -> BackendToolType {
        BackendToolType::NerveTracer
    }

    crate::impl_tool_cache!();

    /// Discard cached output while keeping the remembered input, so clicks still trace.
    fn invalidate_cached_output(&mut self) {
        self.cache.invalidate();
    }

    /// Build the canvas overlays for this tool.
    fn get_overlays(&self, id: strawberry_types::ToolId) -> Option<crate::overlay::ToolOverlay> {
        // Only the overlay is rounded to f32; stored trace positions remain exact integers.
        if !self.state.is_enabled {
            return None;
        }

        let (x, y) = pixel_center(self.state.first_point?)?;
        Some(ToolOverlay {
            tool_id: id,
            z_order: 50,
            elements: vec![OverlayElement::Point {
                x,
                y,
                radius: 2.0,
                color: RgbaColor::new(255, 50, 100, 255),
            }],
        })
    }
}

impl NerveTracer {
    /// Construct the tool with its initial settings and required resources.
    #[must_use]
    pub fn new(events: ToolEvents) -> Self {
        let state = NerveTracerState {
            shape: Shape::SINGLE_PLANE,
            ..NerveTracerState::default()
        };
        Self {
            cache: ToolCache::new(&state),
            state,
            events,
            annotations: AnnotationAuthor::default(),
            committed_input: None,
        }
    }

    /// Return the final trace layer and its edit permissions for the tool panel.
    fn get_visible_state(&self) -> NerveTracerState {
        let mut state = self.state.clone();
        state.annotation_read_only = self.annotations.read_only;
        state.annotation_revision = self.annotations.revision;
        state.traces = self.annotations.visible.clone();
        state
    }

    /// Start a path segment at `point`, or finish the pending one there by tracing the selected
    /// channel of the viewed position.
    fn trace_to_point(&mut self, point: (u64, u64)) {
        if !self.state.is_enabled {
            return;
        }
        let coordinates = self
            .state
            .traces
            .get_selected_position()
            .with_channel(self.state.selected_channel);
        let Some(image) = self
            .committed_input
            .as_ref()
            .and_then(|input| input.get_plane(coordinates))
        else {
            return;
        };
        let Some(first) = self.state.first_point.take() else {
            self.state.first_point = Some(point);
            return;
        };
        if let Some(segment) = create_path(first, point, image) {
            self.annotations.mark_changed();
            self.state
                .traces
                .get_selected_mut()
                .current_path_segments
                .push(segment);
        }
    }
}
