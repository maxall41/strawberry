use std::mem;

use anyhow::{Context, Result, bail, ensure};
use strawberry_processing::smart_tracer::create_path;
use strawberry_types::{
    AnnotationEdit, AnnotationLayerKey, AnnotationLayerKind, AnnotationLayerTarget,
    AnnotationRecords, CountAnnotations, CountData, ManualAnnotationTool, Position, PositionTraces,
};

use super::super::counter::fitting::{find_counts_within_polygon, ramer_douglas_peucker_closed};
use super::{AnnotationContext, AnnotationEditor, CountReview, Lasso, TraceAnchor, commit_path};

const DELETE_RADIUS: u64 = 6;

impl AnnotationEditor {
    /// Apply the active click tool to an in-bounds image pixel.
    pub(crate) fn click(&mut self, context: &AnnotationContext<'_>, x: u64, y: u64) -> Result<()> {
        let Some(mode) = self.mode else {
            return Ok(());
        };
        let point = (x, y);
        context.ensure_point(point)?;
        match mode {
            ManualAnnotationTool::PlaceCount => self.place_count(context, point),
            ManualAnnotationTool::DeleteCount => self.delete_nearby_counts(context, point),
            ManualAnnotationTool::LassoCounts => Ok(()),
            ManualAnnotationTool::SmartTrace => self.trace_to_point(context, point),
        }
    }

    /// Capture the lasso target and first point for this plane.
    pub(crate) fn start_gesture(
        &mut self,
        context: &AnnotationContext<'_>,
        x: u64,
        y: u64,
    ) -> Result<()> {
        if self.mode != Some(ManualAnnotationTool::LassoCounts) {
            return Ok(());
        }
        let Some(id) = self.get_last_target(context.target.grid, AnnotationLayerKind::Counts)
        else {
            return Ok(());
        };
        let layer = self.get_manual(id, context.target.grid)?;
        let AnnotationRecords::Counts(counts) = &layer.records else {
            return Ok(());
        };
        let Some(type_id) = self
            .get_active_type(AnnotationLayerKey::Manual(id), counts)
            .filter(|_| layer.visible)
        else {
            return Ok(());
        };
        context.ensure_point((x, y))?;
        self.lasso = Some(Lasso {
            target: context.target,
            layer: id,
            type_id,
            points: vec![(x, y)],
        });
        Ok(())
    }

    /// Append a distinct point to the lasso that still owns the gesture.
    pub(crate) fn move_gesture(
        &mut self,
        context: &AnnotationContext<'_>,
        x: u64,
        y: u64,
    ) -> Result<()> {
        if let Some(lasso) = &mut self.lasso
            && lasso.target == context.target
            && lasso.points.last() != Some(&(x, y))
        {
            context.ensure_point((x, y))?;
            lasso.points.push((x, y));
        }
        Ok(())
    }

    /// Delete markers of the captured type within the completed lasso.
    pub(crate) fn end_gesture(&mut self, context: &AnnotationContext<'_>) -> Result<()> {
        let Some(lasso) = self.lasso.take() else {
            return Ok(());
        };
        if lasso.target != context.target || lasso.points.len() < 3 {
            return Ok(());
        }
        let position = context.position();
        let layer = self
            .layers
            .get_mut(&lasso.layer)
            .context("The manual layer was deleted")?;
        let counts = get_counts_mut(&mut layer.records)?;
        let Some(markers) = counts
            .counts
            .get_position_mut(position)
            .get_mut(&lasso.type_id)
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

    /// Add a marker to the active type, creating a manual count layer if needed.
    fn place_count(&mut self, context: &AnnotationContext<'_>, point: (u64, u64)) -> Result<()> {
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
        counts
            .counts
            .get_position_mut(context.position())
            .entry(type_id)
            .or_default()
            .push(CountData {
                position: point,
                size: 0,
            });
        self.mark_changed(id)?;
        Ok(())
    }

    /// Delete nearby markers of the active type using the existing pixel-radius rule.
    fn delete_nearby_counts(
        &mut self,
        context: &AnnotationContext<'_>,
        (x, y): (u64, u64),
    ) -> Result<()> {
        let Some(id) = self.get_last_target(context.target.grid, AnnotationLayerKind::Counts)
        else {
            return Ok(());
        };
        let layer = self.get_manual(id, context.target.grid)?;
        let AnnotationRecords::Counts(counts) = &layer.records else {
            return Ok(());
        };
        let Some(type_id) = self
            .get_active_type(AnnotationLayerKey::Manual(id), counts)
            .filter(|_| layer.visible)
        else {
            return Ok(());
        };
        let counts = get_counts_mut(&mut self.get_manual_mut(id)?.records)?;
        let Some(markers) = counts
            .counts
            .get_position_mut(context.position())
            .get_mut(&type_id)
        else {
            return Ok(());
        };
        let previous = markers.len();
        markers.retain(|count| {
            let dx = count.position.0.abs_diff(x);
            let dy = count.position.1.abs_diff(y);
            dx > DELETE_RADIUS
                || dy > DELETE_RADIUS
                || dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
                    > DELETE_RADIUS.saturating_mul(DELETE_RADIUS)
        });
        if markers.len() != previous {
            self.mark_changed(id)?;
        }
        Ok(())
    }

    /// Start or finish a segment using the exact displayed channel and input context.
    fn trace_to_point(&mut self, context: &AnnotationContext<'_>, point: (u64, u64)) -> Result<()> {
        let id = self.ensure_edit_target(context.target.grid, AnnotationLayerKind::Traces)?;
        let Some(anchor) = self
            .first_point
            .take()
            .filter(|anchor| anchor.target == context.target && anchor.layer == id)
        else {
            self.first_point = Some(TraceAnchor {
                target: context.target,
                layer: id,
                point,
            });
            return Ok(());
        };
        let image = context
            .images
            .get_plane(context.target.coordinates)
            .context("No image available for tracing")?;
        if let Some(segment) = create_path(anchor.point, point, image)
            && segment.len() >= 2
        {
            get_traces_mut(&mut self.get_manual_mut(id)?.records, context.position())?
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
    ) -> Option<u16> {
        self.selected_types
            .get(&layer)
            .copied()
            .filter(|id| counts.names.contains_key(id))
            .or_else(|| counts.names.keys().min().copied())
    }

    /// Return the reviewed index when it still refers to the displayed records.
    pub(super) fn get_review_index(
        &self,
        layer: AnnotationLayerTarget,
        position: Position,
        type_id: u16,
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
        context: &AnnotationContext<'_>,
    ) -> Result<Option<(u64, u64)>> {
        let position = context.position();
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
                let id = self.verify_manual(target, context.target.grid)?;
                let layer = self.get_manual_mut(id)?;
                let selected_type = match &mut layer.records {
                    AnnotationRecords::Counts(counts) => edit_counts(counts, edit, position)?,
                    AnnotationRecords::Traces(traces) => {
                        edit_traces(traces.get_position_mut(position), edit)?;
                        None
                    }
                };
                if let Some(type_id) = selected_type {
                    self.selected_types.insert(target.layer, type_id);
                }
                self.cancel_input();
                self.mark_changed(id)?;
            }
        }
        Ok(None)
    }

    /// Change the type used for review and subsequent count edits.
    fn select_count_type(
        &mut self,
        target: AnnotationLayerTarget,
        type_id: u16,
        context: &AnnotationContext<'_>,
    ) -> Result<()> {
        let (_, records) = self.get_records(target, context)?;
        let AnnotationRecords::Counts(counts) = records else {
            bail!("Select a count layer");
        };
        ensure!(
            counts.names.contains_key(&type_id),
            "This count type no longer exists"
        );
        if self.selected_types.insert(target.layer, type_id) != Some(type_id) {
            self.cancel_input();
            self.review = None;
        }
        Ok(())
    }

    /// Highlight a count row and return its location for centering.
    fn review_count(
        &mut self,
        target: AnnotationLayerTarget,
        type_id: u16,
        index: usize,
        context: &AnnotationContext<'_>,
    ) -> Result<(u64, u64)> {
        let position = context.position();
        let (_, records) = self.get_records(target, context)?;
        let AnnotationRecords::Counts(counts) = records else {
            bail!("Select a count layer");
        };
        let point = get_markers(counts, position, type_id)
            .get(index)
            .context("This count is no longer available")?
            .position;
        self.select_count_type(target, type_id, context)?;
        self.review = Some(CountReview {
            layer: target,
            position,
            type_id,
            index,
        });
        Ok(point)
    }

    /// Walk the currently viewed count group, wrapping at the first and last records.
    fn navigate_counts(
        &mut self,
        target: AnnotationLayerTarget,
        forward: bool,
        context: &AnnotationContext<'_>,
    ) -> Result<Option<(u64, u64)>> {
        let (_, records) = self.get_records(target, context)?;
        let AnnotationRecords::Counts(counts) = records else {
            bail!("Select a count layer");
        };
        let Some(type_id) = self.get_active_type(target.layer, counts) else {
            return Ok(None);
        };
        let position = context.position();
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
fn get_markers(counts: &CountAnnotations, position: Position, type_id: u16) -> &[CountData] {
    counts
        .counts
        .get_position(position)
        .and_then(|groups| groups.get(&type_id))
        .map_or(&[], Vec::as_slice)
}

/// Apply a count mutation and return a newly selected type, when applicable.
fn edit_counts(
    counts: &mut CountAnnotations,
    edit: &AnnotationEdit,
    position: Position,
) -> Result<Option<u16>> {
    match *edit {
        AnnotationEdit::AddCountType => {
            let id = (1..=u16::MAX)
                .find(|id| !counts.names.contains_key(id))
                .context("Too many count types")?;
            counts.names.insert(id, format!("Type {id}"));
            return Ok(Some(id));
        }
        AnnotationEdit::DeleteCountType(id) => {
            ensure!(
                counts.names.remove(&id).is_some(),
                "This count type no longer exists"
            );
            counts.visibility.remove(&id);
            for groups in counts.counts.values_mut() {
                groups.remove(&id);
            }
        }
        AnnotationEdit::ToggleCountTypeVisibility(id) => {
            ensure!(
                counts.names.contains_key(&id),
                "This count type no longer exists"
            );
            let visible = counts.visibility.entry(id).or_insert(true);
            *visible = !*visible;
        }
        AnnotationEdit::DeleteCount { type_id, index } => {
            let markers = counts
                .counts
                .get_position_mut(position)
                .get_mut(&type_id)
                .context("This count is no longer available")?;
            remove_at(markers, index)?;
        }
        _ => bail!("This action requires a trace layer"),
    }
    Ok(None)
}

/// Apply a trace mutation while keeping the path and segment structure.
fn edit_traces(traces: &mut PositionTraces, edit: &AnnotationEdit) -> Result<()> {
    match *edit {
        AnnotationEdit::CommitPath => commit_path(traces),
        AnnotationEdit::DeleteDraft(index) => remove_at(&mut traces.current_path_segments, index)?,
        AnnotationEdit::DeletePath(index) => remove_at(&mut traces.paths, index)?,
        AnnotationEdit::DeleteSegment { path, segment } => {
            let segments = traces
                .paths
                .get_mut(path)
                .context("This path is no longer available")?;
            remove_at(segments, segment)?;
            if segments.is_empty() {
                traces.paths.remove(path);
            }
        }
        _ => bail!("This action requires a count layer"),
    }
    Ok(())
}

/// Remove a validated record index.
fn remove_at<T>(records: &mut Vec<T>, index: usize) -> Result<()> {
    ensure!(index < records.len(), "This record is no longer available");
    records.remove(index);
    Ok(())
}
