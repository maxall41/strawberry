use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, BufWriter, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use strawberry_types::{
    AnnotationGrid, AnnotationLayerKind, AnnotationRecords, CountAnnotations, CountData, CountType,
    ImageCollection, PerPosition, Position, PositionTraces, Shape, TracePath,
};

use super::super::utils::file_io::write_artifact;

const FORMAT_VERSION: u32 = 1;

#[derive(Deserialize)]
struct VersionHeader {
    version: u32,
}

#[derive(Serialize, Deserialize)]
struct AnnotationFile {
    version: u32,
    name: String,
    grid: AnnotationGrid,
    extent: GridExtent,
    #[serde(flatten)]
    payload: LayerPayload,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LayerPayload {
    Counts {
        types: Vec<CountTypeEntry>,
        positions: Vec<PositionEntry<Vec<CountGroup>>>,
    },
    Traces {
        positions: Vec<PositionEntry<Vec<TracePath>>>,
    },
}

impl LayerPayload {
    /// Return the annotation kind stored in this file payload.
    const fn get_kind(&self) -> AnnotationLayerKind {
        match self {
            Self::Counts { .. } => AnnotationLayerKind::Counts,
            Self::Traces { .. } => AnnotationLayerKind::Traces,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CountTypeEntry {
    id: usize,
    name: String,
}

#[derive(Serialize, Deserialize)]
struct CountGroup {
    type_id: usize,
    markers: Vec<CountData>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PlaneDimensions {
    width: u32,
    height: u32,
}

#[derive(Serialize, Deserialize)]
struct PositionEntry<T> {
    position: FilePosition,
    width: u32,
    height: u32,
    records: T,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct FilePosition {
    t: usize,
    z: usize,
    y: usize,
    x: usize,
}

impl From<Position> for FilePosition {
    /// Encode the four stack axes explicitly.
    fn from(position: Position) -> Self {
        Self {
            t: position.t,
            z: position.z,
            y: position.y,
            x: position.x,
        }
    }
}

impl From<FilePosition> for Position {
    /// Restore a saved stack position.
    fn from(position: FilePosition) -> Self {
        Self {
            t: position.t,
            z: position.z,
            y: position.y,
            x: position.x,
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct GridExtent {
    t: usize,
    z: usize,
    y: usize,
    x: usize,
}

impl From<Shape> for GridExtent {
    /// Record position extents without the channel axis.
    fn from(shape: Shape) -> Self {
        Self {
            t: shape.t,
            z: shape.z,
            y: shape.y,
            x: shape.x,
        }
    }
}

pub(super) struct LoadedLayer {
    pub(super) name: String,
    pub(super) records: AnnotationRecords,
}

/// Write one complete annotation layer without replacing an existing file on failure.
pub(super) fn save_layer(
    path: &Path,
    name: &str,
    grid: AnnotationGrid,
    images: &ImageCollection,
    records: &AnnotationRecords,
) -> Result<()> {
    ensure_extension(path, records.get_kind())?;
    let payload = match records {
        AnnotationRecords::Counts(counts) => build_count_payload(counts, images)?,
        AnnotationRecords::Traces(traces) => build_trace_payload(traces, images)?,
    };
    let document = AnnotationFile {
        version: FORMAT_VERSION,
        name: name.to_owned(),
        grid,
        extent: images.get_shape().into(),
        payload,
    };
    write_artifact(path, |file| {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, &document)?;
        writer.flush()?;
        Ok(())
    })
}

/// Build the serialized count payload with deterministic type and position ordering.
fn build_count_payload(
    counts: &CountAnnotations,
    images: &ImageCollection,
) -> Result<LayerPayload> {
    let positions = counts
        .counts
        .iter()
        .filter(|(_, groups)| groups.values().any(|markers| !markers.is_empty()))
        .map(|(position, groups)| {
            let mut groups: Vec<_> = groups
                .iter()
                .filter(|(_, markers)| !markers.is_empty())
                .map(|(&type_id, markers)| CountGroup {
                    type_id,
                    markers: markers.clone(),
                })
                .collect();
            groups.sort_unstable_by_key(|group| group.type_id);
            PositionEntry::new(images, position, groups)
        })
        .collect::<Result<_>>()?;
    let mut types: Vec<_> = counts
        .types
        .iter()
        .map(|(&id, kind)| CountTypeEntry {
            id,
            name: kind.name.clone(),
        })
        .collect();
    types.sort_unstable_by_key(|entry| entry.id);
    Ok(LayerPayload::Counts { types, positions })
}

/// Build the serialized trace payload from all non-empty committed positions.
fn build_trace_payload(
    traces: &PerPosition<PositionTraces>,
    images: &ImageCollection,
) -> Result<LayerPayload> {
    let positions = traces
        .iter()
        .filter(|(_, traces)| !traces.paths.is_empty())
        .map(|(position, traces)| PositionEntry::new(images, position, traces.paths.clone()))
        .collect::<Result<_>>()?;
    Ok(LayerPayload::Traces { positions })
}

/// Parse and validate a complete file before returning any records to the editor.
pub(super) fn load_layer(
    path: &Path,
    grid: AnnotationGrid,
    images: &ImageCollection,
) -> Result<LoadedLayer> {
    let expected_kind = parse_extension_kind(path)?;
    let file = File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    let raw: Value =
        serde_json::from_reader(BufReader::new(file)).context("Invalid annotation file")?;
    let header: VersionHeader =
        serde_json::from_value(raw.clone()).context("Invalid annotation file")?;
    ensure!(
        header.version == FORMAT_VERSION,
        "Unsupported annotation format version {}",
        header.version
    );
    let document: AnnotationFile =
        serde_json::from_value(raw).context("Invalid annotation file")?;
    ensure!(
        document.grid == grid,
        "The saved annotations use a different grid"
    );
    ensure!(
        document.extent == GridExtent::from(images.get_shape()),
        "The saved annotations use different stack dimensions"
    );
    let name = document.name.trim();
    ensure!(!name.is_empty(), "The layer name is empty");
    ensure!(
        document.payload.get_kind() == expected_kind,
        "This file contains another annotation kind"
    );
    let records = match document.payload {
        LayerPayload::Counts { types, positions } => {
            read_count_positions(types, positions, images)?
        }
        LayerPayload::Traces { positions } => read_trace_positions(positions, images)?,
    };
    Ok(LoadedLayer {
        name: name.to_owned(),
        records,
    })
}

/// Reconstruct count records after checking types, dimensions, and pixel bounds.
fn read_count_positions(
    entries: Vec<CountTypeEntry>,
    positions: Vec<PositionEntry<Vec<CountGroup>>>,
    images: &ImageCollection,
) -> Result<AnnotationRecords> {
    let mut types = HashMap::new();
    for CountTypeEntry { id, name } in entries {
        ensure!(id != 0, "Count type IDs must be at least 1");
        let name = name.trim();
        ensure!(!name.is_empty(), "A count type has an empty name");
        ensure!(
            types.insert(id, CountType::new(name)).is_none(),
            "Duplicate count type {id}"
        );
    }
    let mut counts = PerPosition::<HashMap<usize, Vec<CountData>>>::default();
    let mut seen = HashSet::new();
    for entry in positions {
        let position = entry.validate(&mut seen, images)?;
        let mut seen_types = HashSet::new();
        for group in &entry.records {
            ensure!(
                types.contains_key(&group.type_id),
                "Unknown count type {}",
                group.type_id
            );
            ensure!(
                seen_types.insert(group.type_id),
                "Duplicate count type {} at {position:?}",
                group.type_id
            );
            ensure!(
                group
                    .markers
                    .iter()
                    .all(|marker| entry.contains_point(marker.position)),
                "A count is outside the image at {position:?}"
            );
        }
        if entry.records.iter().any(|group| !group.markers.is_empty()) {
            let groups = counts.get_position_mut(position);
            for CountGroup { type_id, markers } in entry.records {
                if !markers.is_empty() {
                    groups.insert(type_id, markers);
                }
            }
        }
    }
    Ok(AnnotationRecords::Counts(CountAnnotations {
        counts,
        types,
    }))
}

/// Reconstruct paths while preserving segment order and checking every point.
fn read_trace_positions(
    positions: Vec<PositionEntry<Vec<TracePath>>>,
    images: &ImageCollection,
) -> Result<AnnotationRecords> {
    let mut traces = PerPosition::default();
    let mut seen = HashSet::new();
    for entry in positions {
        let position = entry.validate(&mut seen, images)?;
        for path in &entry.records {
            ensure!(!path.is_empty(), "An empty path was saved at {position:?}");
            for segment in path {
                ensure!(
                    segment.len() >= 2 && segment.iter().all(|&point| entry.contains_point(point)),
                    "A trace segment is invalid at {position:?}"
                );
            }
        }
        if !entry.records.is_empty() {
            *traces.get_position_mut(position) = PositionTraces {
                paths: entry.records,
                current_path_segments: Vec::new(),
            };
        }
    }
    Ok(AnnotationRecords::Traces(traces))
}

/// Determine the expected annotation kind from the file's extension.
fn parse_extension_kind(path: &Path) -> Result<AnnotationLayerKind> {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        bail!("Choose a .sbcounts or .sbtraces file");
    };
    if extension.eq_ignore_ascii_case("sbcounts") {
        Ok(AnnotationLayerKind::Counts)
    } else if extension.eq_ignore_ascii_case("sbtraces") {
        Ok(AnnotationLayerKind::Traces)
    } else {
        bail!("Choose a .sbcounts or .sbtraces file");
    }
}

/// Verify the filename suffix agrees with the annotation kind.
fn ensure_extension(path: &Path, kind: AnnotationLayerKind) -> Result<()> {
    let expected = match kind {
        AnnotationLayerKind::Counts => "sbcounts",
        AnnotationLayerKind::Traces => "sbtraces",
    };
    ensure!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case(expected)),
        "Choose an annotation file ending in .{expected}"
    );
    Ok(())
}

impl<T> PositionEntry<T> {
    /// Pair position records with their source plane size.
    fn new(images: &ImageCollection, position: Position, records: T) -> Result<Self> {
        let dimensions = get_plane_dimensions(images, position)?;
        Ok(Self {
            position: position.into(),
            width: dimensions.width,
            height: dimensions.height,
            records,
        })
    }

    /// Verify this entry represents a unique, geometrically compatible plane.
    fn validate(&self, seen: &mut HashSet<Position>, images: &ImageCollection) -> Result<Position> {
        let position: Position = self.position.into();
        ensure!(
            seen.insert(position),
            "Duplicate annotation position: {position:?}"
        );
        ensure!(
            get_plane_dimensions(images, position)?
                == PlaneDimensions {
                    width: self.width,
                    height: self.height,
                },
            "Annotation image dimensions differ at {position:?}"
        );
        Ok(position)
    }

    /// Return whether the point falls inside the saved plane.
    fn contains_point(&self, (x, y): (u64, u64)) -> bool {
        x < u64::from(self.width) && y < u64::from(self.height)
    }
}

/// Return the common pixel dimensions of the channels at a position.
fn get_plane_dimensions(images: &ImageCollection, position: Position) -> Result<PlaneDimensions> {
    images
        .get_plane(position.with_channel(0))
        .map(|image| PlaneDimensions {
            width: image.width(),
            height: image.height(),
        })
        .with_context(|| format!("Annotation position is outside the image: {position:?}"))
}
