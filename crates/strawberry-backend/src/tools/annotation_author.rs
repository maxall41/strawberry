use std::{collections::HashMap, mem};

use anyhow::{Result, ensure};
use strawberry_types::{
    AnnotationGrid, AnnotationRecords, AnnotationSelection, AnnotationView, PerPosition, Position,
};

/// Keeps authored positions on their input grid and exposes the final layer for review.
#[derive(Default)]
pub(super) struct AnnotationAuthor<T> {
    grid: AnnotationGrid,
    other_grids: HashMap<AnnotationGrid, PerPosition<T>>,
    pub(super) visible: PerPosition<T>,
    pub(super) read_only: bool,
    pub(super) revision: u64,
    dirty: bool,
    records_changed: bool,
}

impl<T: Clone + Default> AnnotationAuthor<T> {
    /// Read the snapshot belonging to a stage's input grid, even before that pass commits.
    pub(super) fn get_records(
        &self,
        grid: AnnotationGrid,
        active: &PerPosition<T>,
    ) -> PerPosition<T> {
        if grid == self.grid {
            active.clone()
        } else {
            self.other_grids.get(&grid).cloned().unwrap_or_default()
        }
    }

    /// Adopt the editing grid and final layer recorded by a successful pass.
    pub(super) fn commit(
        &mut self,
        active: &mut PerPosition<T>,
        view: &AnnotationView<'_>,
        extract: impl FnOnce(&AnnotationRecords) -> Option<&PerPosition<T>>,
    ) -> bool {
        let read_only = view.input_grid != view.output_grid
            || !view
                .layer
                .is_some_and(strawberry_types::AnnotationLayer::is_direct);
        let changed = self.grid != view.input_grid || self.read_only != read_only;
        let selected = active.get_selected_position();
        if self.grid != view.input_grid {
            let next = self
                .other_grids
                .remove(&view.input_grid)
                .unwrap_or_default();
            self.other_grids
                .insert(self.grid, mem::replace(active, next));
            active.select(selected);
            self.grid = view.input_grid;
        }
        self.visible = view
            .layer
            .and_then(|layer| extract(layer.get_records()))
            .cloned()
            .unwrap_or_default();
        self.visible.select(selected);
        self.read_only = read_only;
        self.revision = view.process_revision;
        self.records_changed = false;
        changed
    }

    /// Select a plane in the final annotation layer for review.
    pub(super) const fn select_position(&mut self, position: Position) {
        self.visible.select(position);
    }

    /// Visit authored records parked on other grids for tool-wide type changes.
    pub(super) fn other_records_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.other_grids
            .values_mut()
            .flat_map(PerPosition::values_mut)
    }

    /// Schedule replay of the annotation pipeline and invalidate older index edits.
    pub(super) const fn mark_changed(&mut self) {
        self.dirty = true;
        self.records_changed = true;
    }

    /// Return and clear the request to replay annotation processing.
    pub(super) fn take_changes(&mut self) -> bool {
        mem::take(&mut self.dirty)
    }

    /// Check that the final layer allows positional edits here.
    pub(super) fn ensure_editable(&self) -> Result<()> {
        ensure!(
            !self.read_only,
            "This annotation layer is transformed. Edit it before the downstream transformation"
        );
        Ok(())
    }

    /// Check the layer and position that supplied an index in the tool panel.
    pub(super) fn ensure_selection(&self, selection: AnnotationSelection) -> Result<()> {
        self.ensure_editable()?;
        ensure!(
            !self.records_changed
                && selection.revision == self.revision
                && selection.position == self.visible.get_selected_position(),
            "Annotations changed. Select the record again"
        );
        Ok(())
    }
}
