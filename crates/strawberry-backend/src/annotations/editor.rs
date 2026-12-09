use std::mem;

use anyhow::{Context, Result, bail, ensure};
use strawberry_processing::smart_tracer::create_path;
use strawberry_types::{
    AnnotationEdit, AnnotationGrid, AnnotationLayerKey, AnnotationLayerKind, AnnotationLayerTarget,
    AnnotationRecords, CountAnnotations, CountData, CountType, ManualAnnotationTool, ManualLayerId,
    PerPosition, Position, PositionTraces,
};

use super::{
    ActiveInput, AnnotationContext, AnnotationEditor, CountReview, ImagePoint, Lasso, TraceAnchor,
    commit_path,
    fitting::{find_counts_within_polygon, ramer_douglas_peucker_closed},
};

const DELETE_RADIUS: u64 = 6;

/// Visible manual count layer and active count type targeted by destructive canvas tools.
#[derive(Clone, Copy)]
struct ActiveCountTarget {
    layer: ManualLayerId,
    type_id: usize,
}

/// Outcome of applying a count-layer mutation.
enum CountEditOutcome {
    Changed,
    SelectedType(usize),
    DeletedType(usize),
}

impl AnnotationEditor {
    /// Apply the active click tool to an in-bounds image pixel.
    pub(super) fn handle_click(
        &mut self,
        context: &AnnotationContext,
        point: ImagePoint,
    ) -> Result<()> {
        let Some(mode) = self.mode else {
            return Ok(());
        };
        context.ensure_point_in_bounds(point)?;
        match mode {
            ManualAnnotationTool::PlaceCount => self.place_count(context, point),
            ManualAnnotationTool::DeleteCount => self.delete_nearby_counts(context, point),
            ManualAnnotationTool::LassoCounts => Ok(()),
            ManualAnnotationTool::SmartTrace => self.trace_to_point(context, point),
        }
    }

    /// Capture the lasso target and first point for this plane.
    pub(super) fn start_gesture(
        &mut self,
        context: &AnnotationContext,
        point: ImagePoint,
    ) -> Result<()> {
        if self.mode != Some(ManualAnnotationTool::LassoCounts) {
            return Ok(());
        }
        let Some(target) = self.resolve_visible_count_target(context.target.grid)? else {
            return Ok(());
        };
        context.ensure_point_in_bounds(point)?;
        self.active_input = Some(ActiveInput::Lasso(Lasso {
            target: context.target,
            layer: target.layer,
            type_id: target.type_id,
            points: vec![(point.x, point.y)],
        }));
        Ok(())
    }

    /// Append a distinct point to the lasso that still owns the gesture.
    pub(super) fn move_gesture(
        &mut self,
        context: &AnnotationContext,
        point: ImagePoint,
    ) -> Result<()> {
        if let Some(ActiveInput::Lasso(lasso)) = &mut self.active_input
            && lasso.target == context.target
            && lasso.points.last() != Some(&(point.x, point.y))
        {
            context.ensure_point_in_bounds(point)?;
            lasso.points.push((point.x, point.y));
        }
        Ok(())
    }

    /// Delete markers of the captured type within the completed lasso.
    pub(super) fn end_gesture(&mut self, context: &AnnotationContext) -> Result<()> {
        let Some(ActiveInput::Lasso(lasso)) = self.active_input.take() else {
            return Ok(());
        };
        if lasso.target != context.target || lasso.points.len() < 3 {
            return Ok(());
        }
        let position = context.get_position();
        let layer = self.get_manual_mut(lasso.layer)?;
        let counts = get_counts_mut(&mut layer.records)?;
        let Some(markers) = counts
            .counts
            .get_existing_position_mut(position)
            .and_then(|groups| groups.get_mut(&lasso.type_id))
        else {
            return Ok(());
        };
        let previous = markers.len();
        let polygon = ramer_douglas_peucker_closed(lasso.points);
        *markers = find_counts_within_polygon(&polygon, mem::take(markers));
        if markers.len() != previous {
            self.mark_changed(lasso.layer)?;
        }
        Ok(())
    }

    /// Resolve the active manual count layer and type when both are visible for editing.
    fn resolve_visible_count_target(
        &self,
        grid: AnnotationGrid,
    ) -> Result<Option<ActiveCountTarget>> {
        let Some(id) = self.get_last_target(grid, AnnotationLayerKind::Counts) else {
            return Ok(None);
        };
        let layer = self.get_manual(id, grid)?;
        let AnnotationRecords::Counts(counts) = &layer.records else {
            return Ok(None);
        };
        let Some(type_id) = self
            .get_active_type(AnnotationLayerKey::Manual(id), counts)
            .filter(|&type_id| layer.visible && counts.is_type_visible(type_id))
        else {
            return Ok(None);
        };
        Ok(Some(ActiveCountTarget { layer: id, type_id }))
    }

    /// Add a marker to the active type, revealing it and creating a count layer if needed.
    fn place_count(&mut self, context: &AnnotationContext, point: ImagePoint) -> Result<()> {
        let id = self.ensure_edit_target(context.target.grid, AnnotationLayerKind::Counts)?;
        let key = AnnotationLayerKey::Manual(id);
        let AnnotationRecords::Counts(counts) = &self.get_manual(id, context.target.grid)?.records
        else {
            bail!("Select a count layer");
        };
        let type_id = self
            .get_active_type(key, counts)
            .context("Add a count type first")?;
        let counts = get_counts_mut(&mut self.get_manual_mut(id)?.records)?;
        if let Some(kind) = counts.types.get_mut(&type_id) {
            kind.visible = true;
        }
        counts
            .counts
            .get_position_mut(context.get_position())
            .entry(type_id)
            .or_default()
            .push(CountData {
                position: (point.x, point.y),
                size: 0,
            });
        self.mark_changed(id)?;
        Ok(())
    }

    /// Delete nearby markers of the active type using the existing pixel-radius rule.
    fn delete_nearby_counts(
        &mut self,
        context: &AnnotationContext,
        point: ImagePoint,
    ) -> Result<()> {
        let Some(target) = self.resolve_visible_count_target(context.target.grid)? else {
            return Ok(());
        };
        let counts = get_counts_mut(&mut self.get_manual_mut(target.layer)?.records)?;
        let Some(markers) = counts
            .counts
            .get_existing_position_mut(context.get_position())
            .and_then(|groups| groups.get_mut(&target.type_id))
        else {
            return Ok(());
        };
        let previous = markers.len();
        markers.retain(|count| {
            let dx = count.position.0.abs_diff(point.x);
            let dy = count.position.1.abs_diff(point.y);
            dx > DELETE_RADIUS
                || dy > DELETE_RADIUS
                || dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
                    > DELETE_RADIUS.saturating_mul(DELETE_RADIUS)
        });
        if markers.len() != previous {
            self.mark_changed(target.layer)?;
        }
        Ok(())
    }

    /// Start or finish a segment using the exact displayed channel and input context.
    fn trace_to_point(&mut self, context: &AnnotationContext, point: ImagePoint) -> Result<()> {
        let id = self.ensure_edit_target(context.target.grid, AnnotationLayerKind::Traces)?;
        let anchor = match self.active_input.take() {
            Some(ActiveInput::TraceAnchor(anchor))
                if anchor.target == context.target && anchor.layer == id =>
            {
                anchor
            }
            _ => {
                self.active_input = Some(ActiveInput::TraceAnchor(TraceAnchor {
                    target: context.target,
                    layer: id,
                    point: (point.x, point.y),
                }));
                return Ok(());
            }
        };
        let image = context
            .images
            .get_plane(context.target.coordinates)
            .context("No image available for tracing")?;
        if let Some(segment) = create_path(anchor.point, (point.x, point.y), image)
            && segment.len() >= 2
        {
            get_traces_mut(
                &mut self.get_manual_mut(id)?.records,
                context.get_position(),
            )?
            .current_path_segments
            .push(segment);
            self.mark_changed(id)?;
        }
        Ok(())
    }

    /// Resolve the active count type, falling back to the first type if needed.
    pub(super) fn get_active_type(
        &self,
        layer: AnnotationLayerKey,
        counts: &CountAnnotations,
    ) -> Option<usize> {
        self.selected_types
            .get(&layer)
            .copied()
            .filter(|id| counts.types.contains_key(id))
            .or_else(|| counts.types.keys().min().copied())
    }

    /// Return the reviewed index when it still refers to the displayed records.
    pub(super) fn get_review_index(
        &self,
        layer: AnnotationLayerTarget,
        position: Position,
        type_id: usize,
    ) -> Option<usize> {
        self.review
            .filter(|review| {
                review.layer == layer && review.position == position && review.type_id == type_id
            })
            .map(|review| review.index)
    }

    /// Apply review and record actions after validating the layer's revision.
    pub(super) fn edit(
        &mut self,
        target: AnnotationLayerTarget,
        edit: &AnnotationEdit,
        context: &AnnotationContext,
    ) -> Result<Option<ImagePoint>> {
        let position = context.get_position();
        match *edit {
            AnnotationEdit::SelectCountType(type_id) => {
                self.select_count_type(target, type_id, context)?;
            }
            AnnotationEdit::ReviewCount { type_id, index } => {
                return self.review_count(target, type_id, index, context).map(Some);
            }
            AnnotationEdit::NavigateCounts { forward } => {
                return self.navigate_counts(target, forward, context);
            }
            _ => {
                let id = self.verify_manual_target(target, context.target.grid)?;
                let layer = self.get_manual_mut(id)?;
                let changed = match &mut layer.records {
                    AnnotationRecords::Counts(counts) => {
                        match edit_counts(counts, edit, position)? {
                            CountEditOutcome::SelectedType(type_id) => {
                                self.selected_types.insert(target.get_key(), type_id);
                            }
                            CountEditOutcome::DeletedType(type_id) => {
                                if self.selected_types.get(&target.get_key()) == Some(&type_id) {
                                    self.selected_types.remove(&target.get_key());
                                }
                            }
                            CountEditOutcome::Changed => {}
                        }
                        true
                    }
                    AnnotationRecords::Traces(traces) => edit_traces(traces, edit, position)?,
                };
                if changed {
                    self.cancel_input();
                    self.mark_changed(id)?;
                }
            }
        }
        Ok(None)
    }

    /// Change the type used for review and subsequent count edits.
    fn select_count_type(
        &mut self,
        target: AnnotationLayerTarget,
        type_id: usize,
        context: &AnnotationContext,
    ) -> Result<()> {
        let (_, records) = self.get_records(target, context)?;
        let AnnotationRecords::Counts(counts) = records else {
            bail!("Select a count layer");
        };
        ensure!(
            counts.types.contains_key(&type_id),
            "This count type no longer exists"
        );
        self.apply_selected_count_type(target.get_key(), type_id);
        Ok(())
    }

    /// Record a newly chosen count type, clearing active input and review if it changed.
    fn apply_selected_count_type(&mut self, layer: AnnotationLayerKey, type_id: usize) {
        if self.selected_types.insert(layer, type_id) != Some(type_id) {
            self.cancel_input();
            self.review = None;
        }
    }

    /// Highlight a count row and return its location for centering.
    fn review_count(
        &mut self,
        target: AnnotationLayerTarget,
        type_id: usize,
        index: usize,
        context: &AnnotationContext,
    ) -> Result<ImagePoint> {
        let position = context.get_position();
        let (_, records) = self.get_records(target, context)?;
        let AnnotationRecords::Counts(counts) = records else {
            bail!("Select a count layer");
        };
        ensure!(
            counts.types.contains_key(&type_id),
            "This count type no longer exists"
        );
        let (x, y) = get_markers(counts, position, type_id)
            .get(index)
            .context("This count is no longer available")?
            .position;
        self.apply_selected_count_type(target.get_key(), type_id);
        self.review = Some(CountReview {
            layer: target,
            position,
            type_id,
            index,
        });
        Ok(ImagePoint { x, y })
    }

    /// Walk the currently viewed count group, wrapping at the first and last records.
    fn navigate_counts(
        &mut self,
        target: AnnotationLayerTarget,
        forward: bool,
        context: &AnnotationContext,
    ) -> Result<Option<ImagePoint>> {
        let (_, records) = self.get_records(target, context)?;
        let AnnotationRecords::Counts(counts) = records else {
            bail!("Select a count layer");
        };
        let Some(type_id) = self.get_active_type(target.get_key(), counts) else {
            return Ok(None);
        };
        let position = context.get_position();
        let count = get_markers(counts, position, type_id).len();
        if count == 0 {
            return Ok(None);
        }
        let previous = self
            .get_review_index(target, position, type_id)
            .filter(|&i| i < count);
        let index = match (previous, forward) {
            (Some(i), true) => i.saturating_add(1).checked_rem(count).unwrap_or_default(),
            (Some(i), false) => i.checked_sub(1).unwrap_or_else(|| count.saturating_sub(1)),
            (None, true) => 0,
            (None, false) => count.saturating_sub(1),
        };
        self.review_count(target, type_id, index, context).map(Some)
    }
}

/// Return mutable count records for the applicable layer kind.
fn get_counts_mut(records: &mut AnnotationRecords) -> Result<&mut CountAnnotations> {
    match records {
        AnnotationRecords::Counts(counts) => Ok(counts),
        AnnotationRecords::Traces(_) => bail!("Select a count layer"),
    }
}

/// Return trace records at the requested position.
fn get_traces_mut(
    records: &mut AnnotationRecords,
    position: Position,
) -> Result<&mut PositionTraces> {
    match records {
        AnnotationRecords::Traces(traces) => Ok(traces.get_position_mut(position)),
        AnnotationRecords::Counts(_) => bail!("Select a trace layer"),
    }
}

/// Return markers of the requested type at the viewed position.
pub(super) fn get_markers(
    counts: &CountAnnotations,
    position: Position,
    type_id: usize,
) -> &[CountData] {
    counts
        .counts
        .get_position(position)
        .and_then(|groups| groups.get(&type_id))
        .map_or(&[], Vec::as_slice)
}

/// Apply a count mutation and report whether the active type should be updated.
fn edit_counts(
    counts: &mut CountAnnotations,
    edit: &AnnotationEdit,
    position: Position,
) -> Result<CountEditOutcome> {
    match *edit {
        AnnotationEdit::AddCountType => {
            let id = (1..=usize::MAX)
                .find(|id| !counts.types.contains_key(id))
                .context("Too many count types")?;
            counts
                .types
                .insert(id, CountType::new(format!("Type {id}")));
            Ok(CountEditOutcome::SelectedType(id))
        }
        AnnotationEdit::DeleteCountType(id) => {
            ensure!(
                counts.types.remove(&id).is_some(),
                "This count type no longer exists"
            );
            for groups in counts.counts.values_mut() {
                groups.remove(&id);
            }
            Ok(CountEditOutcome::DeletedType(id))
        }
        AnnotationEdit::ToggleCountTypeVisibility(id) => {
            let kind = counts
                .types
                .get_mut(&id)
                .context("This count type no longer exists")?;
            kind.visible = !kind.visible;
            Ok(CountEditOutcome::Changed)
        }
        AnnotationEdit::DeleteCount { type_id, index } => {
            let markers = counts
                .counts
                .get_existing_position_mut(position)
                .and_then(|groups| groups.get_mut(&type_id))
                .context("This count is no longer available")?;
            remove_at(markers, index)?;
            Ok(CountEditOutcome::Changed)
        }
        _ => bail!("This action requires a trace layer"),
    }
}

/// Apply a trace mutation while keeping the path and segment structure, returning whether it changed.
fn edit_traces(
    traces: &mut PerPosition<PositionTraces>,
    edit: &AnnotationEdit,
    position: Position,
) -> Result<bool> {
    match *edit {
        AnnotationEdit::CommitPath => Ok(traces
            .get_existing_position_mut(position)
            .is_some_and(commit_path)),
        AnnotationEdit::DeleteDraft(index) => {
            let position_traces = traces
                .get_existing_position_mut(position)
                .context("This record is no longer available")?;
            remove_at(&mut position_traces.current_path_segments, index)?;
            Ok(true)
        }
        AnnotationEdit::DeletePath(index) => {
            let position_traces = traces
                .get_existing_position_mut(position)
                .context("This record is no longer available")?;
            remove_at(&mut position_traces.paths, index)?;
            Ok(true)
        }
        AnnotationEdit::DeleteSegment { path, segment } => {
            let position_traces = traces
                .get_existing_position_mut(position)
                .context("This path is no longer available")?;
            let segments = position_traces
                .paths
                .get_mut(path)
                .context("This path is no longer available")?;
            remove_at(segments, segment)?;
            if segments.is_empty() {
                position_traces.paths.remove(path);
            }
            Ok(true)
        }
        _ => bail!("This action requires a count layer"),
    }
}

/// Remove a validated record index.
fn remove_at<T>(records: &mut Vec<T>, index: usize) -> Result<()> {
    ensure!(index < records.len(), "This record is no longer available");
    records.remove(index);
    Ok(())
}
