use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Result, ensure};

use crate::{
    Coordinates, CountData, CounterMode, ImageCollection, PerPosition, Position, PositionCounts,
    PositionTraces, Shape, ToolId,
};

/// The coordinate grid within one loaded collection.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub enum AnnotationGrid {
    #[default]
    Native,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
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
    pub counts: PerPosition<PositionCounts>,
    pub mode: CounterMode,
    pub names: HashMap<u16, String>,
    pub visibility: HashMap<u16, bool>,
    pub measured: bool,
    pub active_type: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotationRecords {
    Counts(CountAnnotations),
    Traces(PerPosition<PositionTraces>),
}

impl AnnotationRecords {
    /// Return the kind of data carried by this layer.
    const fn kind(&self) -> AnnotationLayerKind {
        match self {
            Self::Counts(_) => AnnotationLayerKind::Counts,
            Self::Traces(_) => AnnotationLayerKind::Traces,
        }
    }
}

/// Records contributed by one producer, with their correspondence to its editable input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationLayer {
    pub id: AnnotationLayerId,
    records: Arc<AnnotationRecords>,
    transformed: bool,
}

impl AnnotationLayer {
    /// Create a directly editable layer from a producer's records.
    #[must_use]
    pub fn new(producer: ToolId, records: AnnotationRecords) -> Self {
        let kind = records.kind();
        Self {
            id: AnnotationLayerId { producer, kind },
            records: Arc::new(records),
            transformed: false,
        }
    }

    /// Borrow the layer's current records.
    #[must_use]
    pub fn get_records(&self) -> &AnnotationRecords {
        &self.records
    }

    /// Return whether the layer still corresponds directly to the producer's records.
    #[must_use]
    pub const fn is_direct(&self) -> bool {
        !self.transformed
    }

    /// Edit a downstream copy and mark its record correspondence as transformed.
    pub fn transform(&mut self, change: impl FnOnce(&mut AnnotationRecords)) {
        self.transformed = true;
        change(Arc::make_mut(&mut self.records));
    }

    /// Return whether the selected tile has an XML export for this layer.
    #[must_use]
    pub fn can_export(&self, tile: Position) -> bool {
        match self.get_records() {
            AnnotationRecords::Counts(counts) => match counts.mode {
                CounterMode::Auto => counts.measured,
                CounterMode::Manual => counts.counts.iter().any(|(p, values)| {
                    p.shares_tile_with(tile)
                        && values.manual.values().any(|counts| !counts.is_empty())
                }),
            },
            AnnotationRecords::Traces(traces) => traces.iter().any(|(p, values)| {
                p.shares_tile_with(tile)
                    && values
                        .paths
                        .iter()
                        .flatten()
                        .any(|segment| !segment.is_empty())
            }),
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
    /// Apply one position mapping to every incoming layer, preserving record order.
    pub fn map_annotations(&mut self, map: impl Fn(Position) -> Position) {
        for layer in &mut self.annotations {
            layer.transform(|records| match records {
                AnnotationRecords::Counts(counts) => {
                    counts.counts = counts.counts.map_positions(&map, |merged, slice| {
                        merged.auto.extend_from_slice(&slice.auto);
                        for (&kind, counts) in &slice.manual {
                            merged
                                .manual
                                .entry(kind)
                                .or_default()
                                .extend_from_slice(counts);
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
    pub detections: Option<Arc<HashMap<Position, Vec<CountData>>>>,
}

/// Input geometry and final layer for an editor on a committed result.
pub struct AnnotationView<'a> {
    pub input_grid: AnnotationGrid,
    pub input_shape: Shape,
    pub output_grid: AnnotationGrid,
    pub enabled: bool,
    pub layer: Option<&'a AnnotationLayer>,
    pub process_revision: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnnotationSelection {
    pub revision: u64,
    pub position: Position,
}

/// The visible list entry targeted by a Counter review command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountReviewTarget {
    pub selection: AnnotationSelection,
    pub count_type: u16,
    pub index: usize,
}

/// The plane the foreground viewer was displaying when it captured a gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasTarget {
    pub load_generation: u64,
    pub grid: AnnotationGrid,
    pub coordinates: Coordinates,
}

/// Lightweight export choices for the displayed tile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnnotationExports {
    pub load_generation: u64,
    pub tile: Position,
    pub is_current: bool,
    pub layers: Vec<AnnotationLayerId>,
}
