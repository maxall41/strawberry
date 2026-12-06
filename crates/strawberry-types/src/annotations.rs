use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    Coordinates, CountData, ImageCollection, PerPosition, Position, PositionTraces, ToolId,
    overlay::OverlayElement,
};

/// The coordinate grid within one loaded collection. This changes during, for instance, z-projection.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationGrid {
    #[default]
    Native,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountAnnotations {
    pub counts: PerPosition<HashMap<u16, Vec<CountData>>>,
    pub names: HashMap<u16, String>,
    pub visibility: HashMap<u16, bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotationRecords {
    Counts(CountAnnotations),
    Traces(PerPosition<PositionTraces>),
}

impl AnnotationRecords {
    /// Return the kind of data carried by this layer.
    #[must_use]
    pub const fn kind(&self) -> AnnotationLayerKind {
        match self {
            Self::Counts(_) => AnnotationLayerKind::Counts,
            Self::Traces(_) => AnnotationLayerKind::Traces,
        }
    }
}

/// Annotation records contributed by one pipeline stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationLayer {
    pub id: AnnotationLayerId,
    records: Arc<AnnotationRecords>,
}

impl AnnotationLayer {
    /// Create a generated layer from a producer's records.
    #[must_use]
    pub fn new(producer: ToolId, records: AnnotationRecords) -> Self {
        let kind = records.kind();
        Self {
            id: AnnotationLayerId { producer, kind },
            records: Arc::new(records),
        }
    }

    /// Borrow the layer's current records.
    #[must_use]
    pub fn get_records(&self) -> &AnnotationRecords {
        &self.records
    }

    /// Apply a downstream change to a copy of the incoming records.
    pub fn transform(&mut self, change: impl FnOnce(&mut AnnotationRecords)) {
        change(Arc::make_mut(&mut self.records));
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
    /// Apply one position mapping to every incoming layer, preserving record order.
    pub fn map_annotations(&mut self, map: impl Fn(Position) -> Position) {
        for layer in &mut self.annotations {
            layer.transform(|records| match records {
                AnnotationRecords::Counts(counts) => {
                    counts.counts = counts.counts.map_positions(&map, |merged, slice| {
                        for (&kind, counts) in slice {
                            merged.entry(kind).or_default().extend_from_slice(counts);
                        }
                    });
                }
                AnnotationRecords::Traces(traces) => {
                    *traces = traces.map_positions(&map, |merged, slice| {
                        merged.paths.extend_from_slice(&slice.paths);
                        merged
                            .current_path_segments
                            .extend_from_slice(&slice.current_path_segments);
                    });
                }
            });
        }
    }

    /// Ensure every layer fits the current output Z, time, and tile extents.
    ///
    /// # Errors
    /// Returns an error for annotations outside the output grid.
    pub fn validate_annotations(&self) -> Result<()> {
        let shape = self.images.get_shape();
        let mut ids = HashSet::new();
        for layer in &self.annotations {
            ensure!(ids.insert(layer.id), "Duplicate annotation layer identity");
            ensure!(
                layer.id.kind == layer.get_records().kind(),
                "Annotation layer kind changed"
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

/// Work cached with an image run. Derived counts are available even for an empty measurement.
#[derive(Clone)]
pub struct StageImages {
    pub images: ImageCollection,
    pub derived: ImageAnnotations,
}

impl StageImages {
    /// Wrap images with no image-derived annotation result.
    #[must_use]
    pub const fn new(images: ImageCollection) -> Self {
        Self {
            images,
            derived: ImageAnnotations { detections: None },
        }
    }
}

/// Annotations generated from the pixels of a single image-cache run.
#[derive(Clone, Default)]
pub struct ImageAnnotations {
    pub detections: Option<Arc<CountAnnotations>>,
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

/// The layer and revision referenced by a panel command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnnotationLayerTarget {
    pub layer: AnnotationLayerKey,
    pub revision: u64,
}

/// The manual tool that currently receives canvas input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualAnnotationTool {
    PlaceCount,
    DeleteCount,
    LassoCounts,
    SmartTrace,
}

impl ManualAnnotationTool {
    /// Return the kind of annotation layer this tool edits.
    #[must_use]
    pub const fn kind(self) -> AnnotationLayerKind {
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
    pub id: u16,
    pub name: String,
    pub visible: bool,
}

/// Records and editing state for the selected layer on the displayed plane.
#[derive(Clone, Debug)]
pub enum AnnotationDetails {
    Counts {
        types: Vec<CountTypeSummary>,
        active_type: Option<u16>,
        counts: HashMap<u16, Vec<CountData>>,
        review_index: Option<usize>,
    },
    Traces(PositionTraces),
}

/// Annotation data displayed alongside the current frame.
#[derive(Clone, Debug, Default)]
pub struct AnnotationSnapshot {
    pub layers: Vec<AnnotationLayerSummary>,
    pub selected: Option<AnnotationLayerTarget>,
    pub details: Option<AnnotationDetails>,
    pub mode: Option<ManualAnnotationTool>,
    pub load_confirmation: Option<AnnotationLoadConfirmation>,
    pub overlays: Vec<OverlayElement>,
}
