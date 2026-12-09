use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    Coordinates, ImageCollection, InputGeometry, Position, ToolId, overlay::OverlayElement,
};

/// A single placed or detected count marker on one plane.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CountData {
    pub position: (u64, u64),
    pub size: usize,
}

pub type TraceSegment = Vec<(u64, u64)>;
pub type TracePath = Vec<TraceSegment>;

/// Paths traced on one position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PositionTraces {
    pub paths: Vec<TracePath>,
    pub current_path_segments: Vec<TraceSegment>,
}

/// Values kept separately for each X, Y, Z, T position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerPosition<T> {
    positions: Arc<BTreeMap<Position, Arc<T>>>,
}

impl<T> Default for PerPosition<T> {
    /// Create an empty position-addressed collection.
    fn default() -> Self {
        Self {
            positions: Arc::default(),
        }
    }
}

impl<T: Clone + Default> PerPosition<T> {
    /// Return the recorded value at a specific position.
    #[must_use]
    pub fn get_position(&self, position: Position) -> Option<&T> {
        self.positions.get(&position).map(Arc::as_ref)
    }

    /// Return a mutable reference to an existing position without creating an empty entry.
    pub fn get_existing_position_mut(&mut self, position: Position) -> Option<&mut T> {
        if !self.positions.contains_key(&position) {
            return None;
        }
        Arc::make_mut(&mut self.positions)
            .get_mut(&position)
            .map(Arc::make_mut)
    }

    /// Return a position's value, creating an empty one if needed.
    pub fn get_position_mut(&mut self, position: Position) -> &mut T {
        Arc::make_mut(
            Arc::make_mut(&mut self.positions)
                .entry(position)
                .or_default(),
        )
    }

    /// Iterate over recorded positions and their values in frame-major order.
    pub fn iter(&self) -> impl Iterator<Item = (Position, &T)> {
        self.positions
            .iter()
            .map(|(&position, value)| (position, value.as_ref()))
    }

    /// Map all positions and merge records at coincident destinations in source order.
    #[must_use]
    pub fn map_positions(
        &self,
        map: impl Fn(Position) -> Position,
        mut merge: impl FnMut(&mut T, &T),
    ) -> Self {
        let mut output = Self::default();
        for (position, value) in self.iter() {
            merge(output.get_position_mut(map(position)), value);
        }
        output
    }

    /// Iterate mutably over every recorded position's value.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        Arc::make_mut(&mut self.positions)
            .values_mut()
            .map(Arc::make_mut)
    }
}

/// The coordinate grid within one loaded collection. This changes during, for instance, z-projection.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationGrid {
    #[default]
    Native,
    ZProjection,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationLayerKind {
    Counts,
    Traces,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct AnnotationLayerId {
    pub producer: ToolId,
    pub kind: AnnotationLayerKind,
}

/// Name and visibility state of one count type within a count layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountType {
    pub name: String,
    pub visible: bool,
}

impl CountType {
    /// Create a visible count type with the given display name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            visible: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CountAnnotations {
    pub counts: PerPosition<HashMap<usize, Vec<CountData>>>,
    pub types: HashMap<usize, CountType>,
}

impl CountAnnotations {
    /// Return whether `type_id` exists and is currently visible on the canvas.
    #[must_use]
    pub fn is_type_visible(&self, type_id: usize) -> bool {
        self.types.get(&type_id).is_some_and(|kind| kind.visible)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotationRecords {
    Counts(CountAnnotations),
    Traces(PerPosition<PositionTraces>),
}

impl AnnotationRecords {
    /// Return the kind of data carried by this layer.
    #[must_use]
    pub const fn get_kind(&self) -> AnnotationLayerKind {
        match self {
            Self::Counts(_) => AnnotationLayerKind::Counts,
            Self::Traces(_) => AnnotationLayerKind::Traces,
        }
    }
}

/// Mutable view of a layer's records that cannot change the layer's kind.
pub enum AnnotationRecordsMut<'a> {
    Counts(&'a mut CountAnnotations),
    Traces(&'a mut PerPosition<PositionTraces>),
}

/// Annotation records contributed by one pipeline stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationLayer {
    producer: ToolId,
    records: Arc<AnnotationRecords>,
}

impl AnnotationLayer {
    /// Create a generated layer from a producer's shared records.
    #[must_use]
    pub const fn new(producer: ToolId, records: Arc<AnnotationRecords>) -> Self {
        Self { producer, records }
    }

    /// Return this layer's identity derived from its producer and record kind.
    #[must_use]
    pub fn get_id(&self) -> AnnotationLayerId {
        AnnotationLayerId {
            producer: self.producer,
            kind: self.records.get_kind(),
        }
    }

    /// Borrow the layer's current records.
    #[must_use]
    pub fn get_records(&self) -> &AnnotationRecords {
        &self.records
    }

    /// Apply a downstream kind-preserving change to a copy of the incoming records.
    pub fn transform(&mut self, change: impl FnOnce(AnnotationRecordsMut<'_>)) {
        match Arc::make_mut(&mut self.records) {
            AnnotationRecords::Counts(counts) => change(AnnotationRecordsMut::Counts(counts)),
            AnnotationRecords::Traces(traces) => change(AnnotationRecordsMut::Traces(traces)),
        }
    }
}

/// The image and annotation data flowing through the ordered stages.
#[derive(Clone, Default)]
pub struct PipelineData {
    pub images: ImageCollection,
    pub grid: AnnotationGrid,
    pub annotations: Vec<AnnotationLayer>,
}

impl PipelineData {
    /// Create pipeline data carrying `images` on the default native grid with no annotations.
    #[must_use]
    pub fn from_images(images: ImageCollection) -> Self {
        Self {
            images,
            ..Self::default()
        }
    }

    /// Return the grid coordinate space and stack shape of the current images.
    #[must_use]
    pub fn get_geometry(&self) -> InputGeometry {
        InputGeometry {
            grid: self.grid,
            shape: self.images.get_shape(),
        }
    }

    /// Apply one position mapping to every incoming layer, preserving record order.
    pub fn map_annotations(&mut self, map: impl Fn(Position) -> Position) {
        for layer in &mut self.annotations {
            layer.transform(|records| match records {
                AnnotationRecordsMut::Counts(counts) => {
                    counts.counts = counts.counts.map_positions(&map, |merged, slice| {
                        for (&kind, counts) in slice {
                            merged.entry(kind).or_default().extend_from_slice(counts);
                        }
                    });
                }
                AnnotationRecordsMut::Traces(traces) => {
                    *traces = traces.map_positions(&map, |merged, slice| {
                        merged.paths.extend_from_slice(&slice.paths);
                        if !slice.current_path_segments.is_empty() {
                            merged.paths.push(slice.current_path_segments.clone());
                        }
                    });
                }
            });
        }
    }

    /// Ensure every layer fits the current output Z, time, and tile extents.
    ///
    /// # Errors
    /// Returns an error for duplicate layer identities or annotations outside the output grid.
    pub fn validate_annotations(&self) -> Result<()> {
        let shape = self.images.get_shape();
        let mut ids = HashSet::new();
        for layer in &self.annotations {
            ensure!(
                ids.insert(layer.get_id()),
                "Duplicate annotation layer identity"
            );
            let in_bounds = match layer.get_records() {
                AnnotationRecords::Counts(counts) => counts
                    .counts
                    .iter()
                    .all(|(p, _)| shape.contains_position(p)),
                AnnotationRecords::Traces(traces) => {
                    traces.iter().all(|(p, _)| shape.contains_position(p))
                }
            };
            ensure!(
                in_bounds,
                "Annotation positions fall outside the stage output"
            );
        }
        Ok(())
    }
}

/// A load-local identity for an editable annotation layer.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct ManualLayerId(pub u64);

/// The owner of an annotation layer displayed in the workspace.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum AnnotationLayerKey {
    Manual(ManualLayerId),
    Generated(AnnotationLayerId),
}

/// A manual layer identity and revision referenced by a mutating command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualLayerTarget {
    pub id: ManualLayerId,
    pub revision: u64,
}

/// A generated layer identity and revision referenced by a conversion command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GeneratedLayerTarget {
    pub id: AnnotationLayerId,
    pub revision: u64,
}

/// The layer and revision referenced by a panel command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnnotationLayerTarget {
    Manual(ManualLayerTarget),
    Generated(GeneratedLayerTarget),
}

impl AnnotationLayerTarget {
    /// Return the layer key identifying this target without its revision.
    #[must_use]
    pub const fn get_key(self) -> AnnotationLayerKey {
        match self {
            Self::Manual(target) => AnnotationLayerKey::Manual(target.id),
            Self::Generated(target) => AnnotationLayerKey::Generated(target.id),
        }
    }

    /// Return the revision captured for this layer target.
    #[must_use]
    pub const fn get_revision(self) -> u64 {
        match self {
            Self::Manual(target) => target.revision,
            Self::Generated(target) => target.revision,
        }
    }

    /// Return the manual target when this layer is editable.
    #[must_use]
    pub const fn as_manual(self) -> Option<ManualLayerTarget> {
        match self {
            Self::Manual(target) => Some(target),
            Self::Generated(_) => None,
        }
    }

    /// Return the generated target when this layer is pipeline-generated.
    #[must_use]
    pub const fn as_generated(self) -> Option<GeneratedLayerTarget> {
        match self {
            Self::Manual(_) => None,
            Self::Generated(target) => Some(target),
        }
    }
}

/// The manual tool that currently receives canvas input.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum ManualAnnotationTool {
    PlaceCount,
    DeleteCount,
    LassoCounts,
    SmartTrace,
}

impl ManualAnnotationTool {
    /// Return the kind of annotation layer this tool edits.
    #[must_use]
    pub const fn get_kind(self) -> AnnotationLayerKind {
        match self {
            Self::PlaceCount | Self::DeleteCount | Self::LassoCounts => AnnotationLayerKind::Counts,
            Self::SmartTrace => AnnotationLayerKind::Traces,
        }
    }
}

/// The plane the foreground viewer was displaying when it captured a gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasTarget {
    pub load_generation: u64,
    pub grid: AnnotationGrid,
    pub coordinates: Coordinates,
    pub process_revision: u64,
    pub annotation_input_revision: u64,
}

/// Identifies the manual records the user agreed to discard on image replacement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnnotationLoadConfirmation {
    pub load_generation: u64,
    pub revision: u64,
}

#[derive(Clone, Debug)]
pub struct AnnotationLayerSummary {
    pub target: AnnotationLayerTarget,
    pub name: String,
    pub kind: AnnotationLayerKind,
    pub visible: bool,
    pub has_records: bool,
    pub has_drafts: bool,
}

#[derive(Clone, Debug)]
pub struct CountTypeSummary {
    pub id: usize,
    pub name: String,
    pub visible: bool,
}

/// Records and editing state for the selected layer on the displayed plane.
#[derive(Clone, Debug)]
pub enum AnnotationDetails {
    Counts {
        types: Vec<CountTypeSummary>,
        active_type: Option<usize>,
        counts: HashMap<usize, Vec<CountData>>,
        review_index: Option<usize>,
    },
    Traces(PositionTraces),
}

/// The selected layer paired with its current-plane details.
#[derive(Clone, Debug)]
pub struct SelectedAnnotationLayer {
    pub target: AnnotationLayerTarget,
    pub details: AnnotationDetails,
}

/// Annotation data displayed alongside the current frame.
#[derive(Clone, Debug, Default)]
pub struct AnnotationSnapshot {
    pub layers: Vec<AnnotationLayerSummary>,
    pub selected: Option<SelectedAnnotationLayer>,
    pub mode: Option<ManualAnnotationTool>,
    pub load_confirmation: Option<AnnotationLoadConfirmation>,
    pub overlays: Vec<OverlayElement>,
}
