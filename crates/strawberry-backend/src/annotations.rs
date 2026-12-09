use std::{
    collections::{HashMap, HashSet},
    mem,
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use indexmap::IndexMap;
use strawberry_types::{
    AnnotationCommand, AnnotationGrid, AnnotationLayer, AnnotationLayerId, AnnotationLayerKey,
    AnnotationLayerKind, AnnotationLayerTarget, AnnotationLoadConfirmation, AnnotationRecords,
    CanvasTarget, CountAnnotations, CountType, DraftResolution, GeneratedLayerTarget,
    ImageCollection, ManualAnnotationTool, ManualLayerId, ManualLayerTarget, PerPosition, Position,
    PositionTraces, ToolId, ToolInput,
};

mod editor;
mod file;
mod fitting;
mod presentation;

/// An image-space pixel coordinate returned for viewer centering.
#[derive(Clone, Copy)]
pub struct ImagePoint {
    pub(super) x: u64,
    pub(super) y: u64,
}

pub struct AnnotationContext {
    pub(super) target: CanvasTarget,
    pub(super) images: ImageCollection,
    pub(super) generated: Vec<AnnotationLayer>,
    pub(super) labels: Vec<(ToolId, String)>,
    pub(super) is_current: bool,
}

impl AnnotationContext {
    /// Find a generated layer in the displayed pipeline result.
    fn get_generated(&self, id: AnnotationLayerId) -> Result<&AnnotationLayer> {
        self.generated
            .iter()
            .find(|layer| layer.get_id() == id)
            .context("This generated layer is no longer available")
    }

    /// Return a producer's pipeline instance label.
    fn get_generated_name(&self, id: AnnotationLayerId) -> &str {
        self.labels
            .iter()
            .find(|(tool, _)| *tool == id.producer)
            .map_or("Generated annotations", |(_, label)| label)
    }

    /// Return the annotation position shared by all channels on this plane.
    const fn get_position(&self) -> Position {
        self.target.coordinates.position()
    }

    /// Verify that the current plane contains the given pixel.
    fn ensure_point_in_bounds(&self, point: ImagePoint) -> Result<()> {
        let image = self
            .images
            .get_plane(self.target.coordinates)
            .context("No image available for annotations")?;
        ensure!(
            point.x < u64::from(image.width()) && point.y < u64::from(image.height()),
            "The selected pixel is outside the image"
        );
        Ok(())
    }
}

struct ManualLayer {
    grid: AnnotationGrid,
    name: String,
    records: AnnotationRecords,
    visible: bool,
    revision: u64,
}

#[derive(Clone, Copy)]
struct CountReview {
    layer: AnnotationLayerTarget,
    position: Position,
    type_id: usize,
    index: usize,
}

struct TraceAnchor {
    target: CanvasTarget,
    layer: ManualLayerId,
    point: (u64, u64),
}

struct Lasso {
    target: CanvasTarget,
    layer: ManualLayerId,
    type_id: usize,
    points: Vec<(u64, u64)>,
}

/// Mutually exclusive in-progress manual canvas interaction state.
enum ActiveInput {
    TraceAnchor(TraceAnchor),
    Lasso(Lasso),
}

impl ActiveInput {
    /// Return the manual layer currently referenced by this in-progress input.
    const fn get_layer(&self) -> ManualLayerId {
        match self {
            Self::TraceAnchor(anchor) => anchor.layer,
            Self::Lasso(lasso) => lasso.layer,
        }
    }
}

/// Owns manual annotations and the viewer state for manual and generated layers.
#[derive(Default)]
pub struct AnnotationEditor {
    layers: IndexMap<ManualLayerId, ManualLayer>,
    hidden_generated: HashSet<AnnotationLayerId>,
    selection: HashMap<AnnotationGrid, AnnotationLayerKey>,
    last_targets: HashMap<(AnnotationGrid, AnnotationLayerKind), ManualLayerId>,
    selected_types: HashMap<AnnotationLayerKey, usize>,
    mode: Option<ManualAnnotationTool>,
    active_input: Option<ActiveInput>,
    review: Option<CountReview>,
    next_id: u64,
    manual_revision: u64,
    input_revision: u64,
}

impl AnnotationEditor {
    /// Return the current canvas tool.
    pub(super) const fn get_mode(&self) -> Option<ManualAnnotationTool> {
        self.mode
    }

    /// Identify the editing tool and target used to interpret queued canvas input.
    pub(super) const fn get_input_revision(&self) -> u64 {
        self.input_revision
    }

    /// Cancel unfinished input while preserving completed draft segments.
    pub(super) fn cancel_input(&mut self) {
        self.active_input = None;
        self.input_revision = self.input_revision.wrapping_add(1);
    }

    /// Release canvas input and cancel any in-progress gesture.
    pub(super) fn clear_mode(&mut self) {
        self.mode = None;
        self.cancel_input();
    }

    /// Identify the manual records that would be discarded by a new image load.
    pub(super) fn get_load_confirmation(
        &self,
        generation: u64,
    ) -> Option<AnnotationLoadConfirmation> {
        self.layers
            .values()
            .any(|layer| has_records(&layer.records) || has_drafts(&layer.records))
            .then_some(AnnotationLoadConfirmation {
                load_generation: generation,
                revision: self.manual_revision,
            })
    }

    /// Apply one canvas click or drag event to the active manual annotation mode.
    pub(super) fn handle_canvas_input(
        &mut self,
        input: &ToolInput,
        context: &AnnotationContext,
    ) -> Result<()> {
        match *input {
            ToolInput::HandleClick(x, y) => self.handle_click(context, ImagePoint { x, y }),
            ToolInput::InteractionStart(x, y) => self.start_gesture(context, ImagePoint { x, y }),
            ToolInput::InteractionMove(x, y) => self.move_gesture(context, ImagePoint { x, y }),
            ToolInput::InteractionEnd => self.end_gesture(context),
            ToolInput::Message(_) => Ok(()),
        }
    }

    /// Apply one panel command and optionally return a pixel to center for review.
    pub(super) fn handle_command(
        &mut self,
        command: AnnotationCommand,
        context: &AnnotationContext,
    ) -> Result<Option<ImagePoint>> {
        match command {
            AnnotationCommand::SetMode(mode) => self.set_mode(mode, context.target.grid),
            AnnotationCommand::CreateLayer(kind) => {
                let id = self.create_layer(kind, context.target.grid)?;
                self.select_layer(AnnotationLayerKey::Manual(id), context)?;
            }
            AnnotationCommand::SelectLayer(key) => self.select_layer(key, context)?,
            AnnotationCommand::RenameLayer { target, name } => {
                let id = self.verify_manual(target, context.target.grid)?;
                let name = name.trim();
                ensure!(!name.is_empty(), "Enter a layer name");
                let layer = self.get_manual_mut(id)?;
                if layer.name != name {
                    name.clone_into(&mut layer.name);
                    self.mark_changed(id)?;
                }
            }
            AnnotationCommand::DeleteLayer { target } => {
                let id = self.verify_manual(target, context.target.grid)?;
                self.remove_layer(id)?;
            }
            AnnotationCommand::ToggleVisibility(key) => self.toggle_visible(key, context)?,
            AnnotationCommand::ConvertToManual(target) => {
                self.convert_to_manual(target, context)?;
            }
            AnnotationCommand::Edit { target, edit } => return self.edit(target, &edit, context),
            AnnotationCommand::Save {
                target,
                path,
                drafts,
            } => self.save_layer(target, &path, drafts, context)?,
            AnnotationCommand::Load { path } => {
                self.load_layer(&path, context)?;
            }
        }
        Ok(None)
    }

    /// Select a mode and reveal its last compatible editing layer.
    fn set_mode(&mut self, mode: Option<ManualAnnotationTool>, grid: AnnotationGrid) {
        self.cancel_input();
        self.mode = mode;
        if let Some(mode) = mode
            && let Some(id) = self.get_last_target(grid, mode.get_kind())
            && let Some(layer) = self.layers.get_mut(&id)
        {
            layer.visible = true;
            let key = AnnotationLayerKey::Manual(id);
            self.last_targets.insert((grid, mode.get_kind()), id);
            if self.selection.insert(grid, key) != Some(key) {
                self.review = None;
            }
        }
    }

    /// Select a layer on the displayed grid and remember compatible edit targets.
    fn select_layer(
        &mut self,
        key: AnnotationLayerKey,
        context: &AnnotationContext,
    ) -> Result<()> {
        let grid = context.target.grid;
        let compatible = match key {
            AnnotationLayerKey::Manual(id) => {
                let layer = self.get_manual(id, grid)?;
                let kind = layer.records.get_kind();
                let visible = layer.visible;
                self.last_targets.insert((grid, kind), id);
                self.mode.is_none_or(|mode| mode.get_kind() == kind && visible)
            }
            AnnotationLayerKey::Generated(id) => {
                context.get_generated(id)?;
                false
            }
        };
        let previous = self.selection.insert(grid, key);
        if !compatible {
            if self.mode.is_some() || self.active_input.is_some() {
                self.clear_mode();
            }
        } else if previous != Some(key) {
            self.cancel_input();
        }
        if previous != Some(key) {
            self.review = None;
        }
        Ok(())
    }

    /// Find the last editing layer of this kind, matching the panel's fallback selection order.
    fn get_last_target(
        &self,
        grid: AnnotationGrid,
        kind: AnnotationLayerKind,
    ) -> Option<ManualLayerId> {
        self.last_targets
            .get(&(grid, kind))
            .copied()
            .or_else(|| {
                let AnnotationLayerKey::Manual(id) = self.selection.get(&grid).copied()? else {
                    return None;
                };
                self.layers
                    .get(&id)
                    .filter(|layer| layer.grid == grid && layer.records.get_kind() == kind)
                    .map(|_| id)
            })
            .or_else(|| {
                self.layers
                    .iter()
                    .find(|(_, layer)| layer.grid == grid && layer.records.get_kind() == kind)
                    .map(|(&id, _)| id)
            })
    }

    /// Return the active layer, revealing it and creating one when placement needs it.
    fn ensure_edit_target(
        &mut self,
        grid: AnnotationGrid,
        kind: AnnotationLayerKind,
    ) -> Result<ManualLayerId> {
        let id = if let Some(id) = self.get_last_target(grid, kind) {
            id
        } else {
            self.create_layer(kind, grid)?
        };
        self.get_manual_mut(id)?.visible = true;
        self.last_targets.insert((grid, kind), id);
        let key = AnnotationLayerKey::Manual(id);
        if self.selection.insert(grid, key) != Some(key) {
            self.review = None;
        }
        Ok(id)
    }

    /// Add a blank manual layer with a usable default name and count type.
    fn create_layer(
        &mut self,
        kind: AnnotationLayerKind,
        grid: AnnotationGrid,
    ) -> Result<ManualLayerId> {
        let (name, records) = match kind {
            AnnotationLayerKind::Counts => (
                "Manual counts",
                AnnotationRecords::Counts(CountAnnotations {
                    types: HashMap::from([(1, CountType::new("Type 1"))]),
                    counts: PerPosition::default(),
                }),
            ),
            AnnotationLayerKind::Traces => (
                "Manual traces",
                AnnotationRecords::Traces(PerPosition::default()),
            ),
        };
        let name = self.get_available_name(name, grid);
        self.add_layer(name, grid, records)
    }

    /// Find an unused default name on this grid.
    fn get_available_name(&self, base: &str, grid: AnnotationGrid) -> String {
        let mut name = base.to_owned();
        let mut suffix = 2_u64;
        while self
            .layers
            .values()
            .any(|layer| layer.grid == grid && layer.name == name)
        {
            name = format!("{base} {suffix}");
            suffix = suffix.saturating_add(1);
        }
        name
    }

    /// Insert editable records and allocate an identity local to the image load.
    fn add_layer(
        &mut self,
        name: String,
        grid: AnnotationGrid,
        records: AnnotationRecords,
    ) -> Result<ManualLayerId> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("Too many annotation layers")?;
        let id = ManualLayerId(self.next_id);
        self.layers.insert(
            id,
            ManualLayer {
                grid,
                name,
                records,
                visible: true,
                revision: 0,
            },
        );
        self.manual_revision = self.manual_revision.wrapping_add(1);
        Ok(id)
    }

    /// Remove one manual layer and forget all references to it.
    fn remove_layer(&mut self, id: ManualLayerId) -> Result<()> {
        let kind = self
            .layers
            .get(&id)
            .map(|layer| (layer.grid, layer.records.get_kind()));
        let was_active_target = kind.is_some_and(|(grid, kind)| {
            self.mode.is_some_and(|mode| mode.get_kind() == kind)
                && self.get_last_target(grid, kind) == Some(id)
        });
        let layer = self
            .layers
            .shift_remove(&id)
            .context("This manual layer is no longer available")?;
        let key = AnnotationLayerKey::Manual(id);
        let was_selected = self.selection.get(&layer.grid) == Some(&key);
        if was_selected {
            self.selection.remove(&layer.grid);
        }
        if was_selected || was_active_target {
            self.clear_mode();
        } else if self
            .active_input
            .as_ref()
            .is_some_and(|input| input.get_layer() == id)
        {
            self.cancel_input();
        }
        if was_selected
            || self
                .review
                .is_some_and(|review| review.layer.get_key() == key)
        {
            self.review = None;
        }
        self.last_targets.retain(|_, target| *target != id);
        self.selected_types.remove(&key);
        self.manual_revision = self.manual_revision.wrapping_add(1);
        Ok(())
    }

    /// Increment the revision used by both layer edits and load confirmations.
    fn mark_changed(&mut self, id: ManualLayerId) -> Result<()> {
        let layer = self.get_manual_mut(id)?;
        layer.revision = layer.revision.wrapping_add(1);
        self.manual_revision = self.manual_revision.wrapping_add(1);
        Ok(())
    }

    /// Return a manual layer available on the specified grid.
    fn get_manual(&self, id: ManualLayerId, grid: AnnotationGrid) -> Result<&ManualLayer> {
        self.layers
            .get(&id)
            .filter(|layer| layer.grid == grid)
            .context("The manual layer is no longer available on this grid")
    }

    /// Return a previously resolved manual layer for editing.
    fn get_manual_mut(&mut self, id: ManualLayerId) -> Result<&mut ManualLayer> {
        self.layers
            .get_mut(&id)
            .context("This manual layer was deleted")
    }

    /// Resolve a mutating manual target and reject stale revisions.
    fn verify_manual(
        &self,
        target: ManualLayerTarget,
        grid: AnnotationGrid,
    ) -> Result<ManualLayerId> {
        ensure!(
            self.get_manual(target.id, grid)?.revision == target.revision,
            "Annotations changed. Select the record again"
        );
        Ok(target.id)
    }

    /// Resolve a general target when a command requires an editable manual layer.
    fn verify_manual_target(
        &self,
        target: AnnotationLayerTarget,
        grid: AnnotationGrid,
    ) -> Result<ManualLayerId> {
        let Some(manual) = target.as_manual() else {
            bail!("Select a manual layer to edit its annotations");
        };
        self.verify_manual(manual, grid)
    }

    /// Resolve one layer revision from the current annotation presentation.
    fn get_records<'a>(
        &'a self,
        target: AnnotationLayerTarget,
        context: &'a AnnotationContext,
    ) -> Result<(&'a str, &'a AnnotationRecords)> {
        match target {
            AnnotationLayerTarget::Manual(target) => {
                let layer = self.get_manual(target.id, context.target.grid)?;
                ensure!(
                    layer.revision == target.revision,
                    "Annotations changed. Select the layer again"
                );
                Ok((&layer.name, &layer.records))
            }
            AnnotationLayerTarget::Generated(target) => {
                ensure!(
                    context.target.process_revision == target.revision,
                    "Generated annotations changed. Select the layer again"
                );
                Ok((
                    context.get_generated_name(target.id),
                    context.get_generated(target.id)?.get_records(),
                ))
            }
        }
    }

    /// Change canvas visibility without filtering records.
    fn toggle_visible(
        &mut self,
        key: AnnotationLayerKey,
        context: &AnnotationContext,
    ) -> Result<()> {
        match key {
            AnnotationLayerKey::Manual(id) => {
                let grid = context.target.grid;
                let layer = self.get_manual(id, grid)?;
                let visible = !layer.visible;
                let kind = layer.records.get_kind();
                self.get_manual_mut(id)?.visible = visible;
                if !visible
                    && self.mode.is_some_and(|mode| mode.get_kind() == kind)
                    && self.get_last_target(grid, kind) == Some(id)
                {
                    self.clear_mode();
                }
            }
            AnnotationLayerKey::Generated(id) => {
                context.get_generated(id)?;
                if !self.hidden_generated.remove(&id) {
                    self.hidden_generated.insert(id);
                }
            }
        }
        Ok(())
    }

    /// Create an independent editable copy of a current generated result.
    fn convert_to_manual(
        &mut self,
        target: GeneratedLayerTarget,
        context: &AnnotationContext,
    ) -> Result<()> {
        ensure!(
            context.is_current,
            "No current generated annotations to convert"
        );
        let (name, records) =
            self.get_records(AnnotationLayerTarget::Generated(target), context)?;
        let name = self.get_available_name(&format!("{name} (manual)"), context.target.grid);
        let records = records.clone();
        let copy = self.add_layer(name, context.target.grid, records)?;
        self.select_layer(AnnotationLayerKey::Manual(copy), context)?;
        self.hidden_generated.insert(target.id);
        Ok(())
    }

    /// Load and validate a file, then add it alongside the current manual layers.
    fn load_layer(&mut self, path: &Path, context: &AnnotationContext) -> Result<()> {
        let imported = file::load_layer(path, context.target.grid, &context.images)?;
        let name = self.get_available_name(&imported.name, context.target.grid);
        let id = self.add_layer(name, context.target.grid, imported.records)?;
        self.select_layer(AnnotationLayerKey::Manual(id), context)
    }

    /// Save one revision, applying any draft resolution only after the write succeeds.
    fn save_layer(
        &mut self,
        target: AnnotationLayerTarget,
        path: &Path,
        drafts: DraftResolution,
        context: &AnnotationContext,
    ) -> Result<()> {
        if matches!(target, AnnotationLayerTarget::Generated(_)) {
            ensure!(
                context.is_current,
                "No current generated annotations to save"
            );
        }
        let (name, source) = self.get_records(target, context)?;
        if let (AnnotationLayerTarget::Manual(manual), AnnotationRecords::Traces(traces)) =
            (target, source)
            && has_drafts(source)
        {
            ensure!(
                !matches!(drafts, DraftResolution::RequireResolved),
                "Resolve the draft trace segments before saving"
            );
            let mut resolved = traces.clone();
            for position in resolved.values_mut() {
                if matches!(drafts, DraftResolution::Commit) {
                    commit_path(position);
                } else {
                    position.current_path_segments.clear();
                }
            }
            let records = AnnotationRecords::Traces(resolved);
            file::save_layer(path, name, context.target.grid, &context.images, &records)?;
            self.get_manual_mut(manual.id)?.records = records;
            self.cancel_input();
            self.mark_changed(manual.id)?;
        } else {
            file::save_layer(path, name, context.target.grid, &context.images, source)?;
        }
        Ok(())
    }
}

/// Return whether a layer has committed records anywhere on its grid.
fn has_records(records: &AnnotationRecords) -> bool {
    match records {
        AnnotationRecords::Counts(counts) => counts
            .counts
            .iter()
            .any(|(_, groups)| groups.values().any(|markers| !markers.is_empty())),
        AnnotationRecords::Traces(traces) => {
            traces.iter().any(|(_, records)| !records.paths.is_empty())
        }
    }
}

/// Return whether a trace layer contains completed draft segments.
fn has_drafts(records: &AnnotationRecords) -> bool {
    match records {
        AnnotationRecords::Counts(_) => false,
        AnnotationRecords::Traces(traces) => traces
            .iter()
            .any(|(_, records)| !records.current_path_segments.is_empty()),
    }
}

/// Group completed draft segments at one position into a committed path.
fn commit_path(traces: &mut PositionTraces) -> bool {
    if traces.current_path_segments.is_empty() {
        return false;
    }
    traces
        .paths
        .push(mem::take(&mut traces.current_path_segments));
    true
}
